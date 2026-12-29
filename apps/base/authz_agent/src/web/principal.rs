//! The installed-principal section of the shared automation administration page.
use super::{words, *};
use crate::principals::{LIST, SET};
use bilibi_database::Db;
use bilibi_grid::KeptColumns;
use bilibi_ui::{Fact, Facts, Modal, RowMode};

bilibi_table_columns::table_columns! { "base/authz_agent",
    static GRANTS = bilibi_table_columns::TableColumns::new("authz_system_grants")
        .key(&["principal", "capability"])
        .labels(&[("is_allowed", "Allowed")])
        .shown(&[("is_allowed", "access"), ("company_ids", "companies")]);
}

#[derive(Template)]
#[template(
    source = "{% import \"components.html\" as ui %}{% call ui::stack(parts=parts) %}{% endcall %}",
    ext = "html"
)]
struct DialogBody {
    parts: Vec<Html>,
}

#[derive(Template)]
#[template(
    source = "<div class=\"flex flex-wrap justify-end gap-2\">{% for part in parts %}{{ part }}{% endfor %}</div>",
    ext = "html"
)]
struct DialogActions {
    parts: Vec<Html>,
}

#[derive(Template)]
#[template(
    source = "{% if compact %}<span class=\"text-sm text-ink\" title=\"{{ key }}\">{{ label }}</span>{% else %}<div class=\"leading-tight\"><div class=\"text-sm text-ink\">{{ label }}</div><div class=\"font-mono text-xs text-ink-muted\">{{ key }}</div></div>{% endif %}",
    ext = "html"
)]
struct CapabilityCell<'a> {
    label: &'a str,
    key: &'a str,
    compact: bool,
}

struct Review {
    input: Value,
    facts: Value,
    error: String,
}

/// One installed principal/capability pair as the grid shows, filters and orders it.
struct PrincipalRow {
    key: String,
    principal_raw: String,
    principal: String,
    capability_raw: String,
    capability: String,
    access: &'static str,
    companies: String,
    capability_cell: Html,
    actions: Html,
}

impl PrincipalRow {
    fn matches(&self, search: &str) -> bool {
        bilibi_ui::matches_search(
            search,
            &[
                &self.principal_raw,
                &self.principal,
                &self.capability_raw,
                &self.capability,
                &self.companies,
                self.access,
            ],
        )
    }

    fn sort_key(&self, key: &str) -> &str {
        match key {
            "capability" => &self.capability,
            "access" => self.access,
            "companies" => &self.companies,
            _ => &self.principal,
        }
    }
}

pub(super) struct PrincipalState {
    /// The grid's search, filters and sort, under the `principals_` prefix.
    pub(super) list: ListState,
    pub(super) columns: KeptColumns,
    pending: Option<Review>,
}

impl PrincipalState {
    pub(super) fn new(
        views: &std::sync::Arc<bilibi_grid::PageViews>,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        let vocabulary = bilibi_authz::vocabulary()?;
        let mut principals = vec![String::new()];
        principals.extend(
            vocabulary
                .system_principals
                .keys()
                .map(|name| (*name).to_owned()),
        );
        let allowed: Vec<&str> = principals.iter().map(String::as_str).collect();
        let spec = ListSpec {
            sortable: [
                ("principal", SortDir::Asc),
                ("capability", SortDir::Asc),
                ("access", SortDir::Asc),
                ("companies", SortDir::Asc),
            ]
            .into_iter()
            .map(|(key, dir)| (key.to_owned(), dir))
            .collect(),
            default_sort: Some("principal".into()),
            param_prefix: "principals_".into(),
            filters: [
                ("principal".to_owned(), Filter::one_of(&allowed, "")),
                (
                    "access".to_owned(),
                    Filter::one_of(
                        &[
                            "",
                            "granted-default",
                            "not-granted-default",
                            "granted",
                            "denied",
                        ],
                        "",
                    ),
                ),
            ]
            .into_iter()
            .collect(),
            omit_defaults: true,
            ..ListSpec::default()
        }
        .shared()
        .map_err(|_| Error::Internal)?;
        Ok(Self {
            list: ListState::parse(query, spec).map_err(|_| Error::Internal)?,
            // columns: GRANTS
            columns: KeptColumns::later(
                views.clone(),
                "base-authz-agent-principals",
                ListColumns::mount(
                    "automation-principals",
                    vec![
                        BuiltinColumn::new("principal", "System principal").sortable("principal"),
                        BuiltinColumn::new("capability", "Capability").sortable("capability"),
                        BuiltinColumn::new("access", "Access").sortable("access"),
                        BuiltinColumn::new("companies", "Named companies").sortable("companies"),
                    ],
                )
                .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            pending: None,
        })
    }

    /// The same list spec, parsed from a new address.
    pub(super) fn parse(&self, values: &HashMap<String, String>) -> Result<ListState> {
        ListState::parse(values, self.list.spec().clone().into()).map_err(|_| Error::Internal)
    }

    /// The principal filter's choices: every installed principal, by its plain name.
    fn principal_choices(&self) -> Result<Vec<Choice>> {
        Ok(std::iter::once(Choice::new("All system principals", ""))
            .chain(
                bilibi_authz::vocabulary()?
                    .system_principals
                    .keys()
                    .map(|name| Choice::new(words::principal(name), *name)),
            )
            .collect())
    }
}

fn fact<'a>(title: &'a str, value: &str) -> Fact<'a> {
    Fact {
        title,
        id: "",
        value: Html::text(value),
    }
}

fn token(
    principal: &str,
    capability: &str,
    rule: &str,
    expected: &str,
    expected_companies: &[i64],
) -> String {
    json!({
        "principal": principal,
        "capability": capability,
        "rule": rule,
        "expected_rule": expected,
        "expected_company_ids": expected_companies,
    })
    .to_string()
}

impl State {
    pub(super) async fn principal_event(
        &mut self,
        request: &mut LiveRequest<'_, Scope>,
        value: &Value,
    ) -> Result<bool> {
        let event = text(&value["type"]);
        match event {
            "clear-flash" => {
                if let Some(review) = self.principals.pending.as_mut() {
                    review.error.clear();
                }
                return Ok(false);
            }
            "principal-filters" => self.principals.list.apply_filters(&posted_filters(value)?),
            "principals-grid" => {
                if let ColumnsOutcome::Sort(key) = self
                    .principals
                    .columns
                    .handle(
                        request.db,
                        request.scope,
                        &params::string_values_checked(value, params::FIELD_LIMIT)
                            .map_err(Error::refused)?,
                    )
                    .await
                {
                    self.principals.list.next_sort(&key);
                }
            }
            "request-principal" => {
                let input: Value =
                    serde_json::from_str(text(&value["change"])).map_err(|_| Error::Invalid)?;
                let call = Call {
                    scope: request.scope,
                    credential: request.credential,
                    service: PAGES,
                    event,
                    contract: SET,
                };
                match self
                    .pages
                    .contracts
                    .preview(request.db, &call, input.clone())
                    .await
                {
                    Ok(reply) if reply["valid"] == true => {
                        let facts = reply["results"][0]["preview"]["result"].clone();
                        self.pending = None;
                        self.principals.pending = Some(Review {
                            input,
                            facts,
                            error: String::new(),
                        });
                    }
                    Err(ContractError::Backend(
                        error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                    )) => return Err(error),
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.flash(
                            StatusKind::Error,
                            bilibi_ui::forbidden("change automation access"),
                        );
                    }
                    _ => self.flash(StatusKind::Error, bilibi_ui::stale_record()),
                }
            }
            "cancel-principal" => self.principals.pending = None,
            "confirm-principal" => {
                let Some(review) = self.principals.pending.as_ref() else {
                    return Ok(true);
                };
                let call = Call {
                    scope: request.scope,
                    credential: request.credential,
                    service: PAGES,
                    event,
                    contract: SET,
                };
                match self
                    .pages
                    .contracts
                    .commit(request.db, &call, review.input.clone())
                    .await
                {
                    Ok(_) => {
                        self.principals.pending = None;
                        self.flash(StatusKind::Success, "System principal access changed.");
                    }
                    Err(ContractError::Backend(
                        error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                    )) => return Err(error),
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        if let Some(review) = self.principals.pending.as_mut() {
                            review.error = bilibi_ui::forbidden("change automation access");
                        }
                    }
                    Err(_) => {
                        if let Some(review) = self.principals.pending.as_mut() {
                            review.error = bilibi_ui::stale_record().into();
                        }
                    }
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) async fn principal_card(&mut self, db: &mut Db, scope: &Scope) -> Result<Html> {
        let reply = self
            .pages
            .contracts
            .read(db, scope, LIST, &json!({}))
            .await
            .map_err(backend)?;
        let compact = self.principals.columns.mode() == RowMode::Compact;
        let vocabulary = bilibi_authz::vocabulary()?;
        let search = self.principals.list.search.clone();
        let principal_filter = self
            .principals
            .list
            .filters
            .get("principal")
            .cloned()
            .unwrap_or_default();
        let access_filter = self
            .principals
            .list
            .filters
            .get("access")
            .cloned()
            .unwrap_or_default();
        let (sort, dir) = sort_of(&self.principals.list, "principal");
        let mut rows = Vec::new();
        for item in reply["result"]["entries"].as_array().into_iter().flatten() {
            let principal = text(&item["principal"]);
            let capability = text(&item["capability"]);
            let principal_name = words::principal(principal);
            let capability_name = vocabulary.capability_name(capability);
            let company_ids: Vec<i64> = item["company_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_i64)
                .collect();
            let company_names: Vec<&str> = item["company_names"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let companies = if company_names.is_empty() {
                "—".to_owned()
            } else {
                company_names.join(", ")
            };
            let current = text(&item["rule"]);
            let granted = item["granted"] == true;
            let access = words::access(current, granted);
            if !principal_filter.is_empty() && principal != principal_filter {
                continue;
            }
            if !access_filter.is_empty() && access != access_filter {
                continue;
            }
            let mut actions = Html::EMPTY;
            for (rule, label, permission) in [
                ("allow", "Grant", "can_allow"),
                ("deny", "Deny", "can_deny"),
                ("clear", "Use default", "can_clear"),
            ] {
                // A key held by default needs no Grant.
                let held = rule == "allow" && current == "clear" && granted;
                if rule == current || item[permission] != true || held {
                    continue;
                }
                let value = token(principal, capability, rule, current, &company_ids);
                // Only a change that takes access away is destructive.
                let revokes =
                    granted && (rule == "deny" || (rule == "clear" && !company_ids.is_empty()));
                actions.push(&render(Button {
                    event: "request-principal",
                    name: "change",
                    value: &value,
                    class: "whitespace-nowrap",
                    variant: if revokes {
                        ButtonVariant::Danger
                    } else {
                        ButtonVariant::Secondary
                    },
                    body: Html::text(label),
                    ..Button::default()
                })?);
            }
            if actions.is_empty() {
                actions = Html::text("No permitted changes.");
            }
            let capability_cell = render(CapabilityCell {
                label: &capability_name,
                key: capability,
                compact,
            })?;
            let row = PrincipalRow {
                key: format!("{principal}:{capability}"),
                principal_raw: principal.to_owned(),
                principal: principal_name,
                capability_raw: capability.to_owned(),
                capability: capability_name,
                access: words::access_word(current, granted),
                companies,
                capability_cell,
                actions,
            };
            if row.matches(&search) {
                rows.push(row);
            }
        }
        rows.sort_by(|a, b| {
            order(dir, a.sort_key(&sort), b.sort_key(&sort)).then_with(|| a.key.cmp(&b.key))
        });
        let flex: Vec<FlexRow> = rows
            .iter()
            .map(|row| {
                let mut line = FlexRow::new(row.key.as_str())
                    .slot("principal", Html::text(&row.principal))
                    .slot("capability", row.capability_cell.clone())
                    .slot("access", Html::text(row.access))
                    .slot("companies", Html::text(&row.companies));
                line.actions = row.actions.clone();
                line
            })
            .collect();
        self.principals.columns.load(&rows, |row| row.key.clone());
        // The row's own key already names both, apart by its first colon.
        let keys = rows.iter().filter_map(|row| {
            let (principal, capability) = row.key.split_once(':')?;
            let stored = bilibi_table_columns::composite(&[&principal, &capability]);
            Some((row.key.clone(), stored))
        });
        GRANTS
            .load_keyed(db, scope, &mut self.principals.columns, keys)
            .await?;
        let mut table = FlexTable::new(
            "automation-principals",
            self.principals.columns.flex_columns(),
            flex,
        )
        .phone_columns(&["principal", "capability", "access"])
        .sorted(
            self.principals.list.sort_by.as_deref(),
            self.principals.list.sort_dir,
        );
        table.event = "principals-grid";
        table.actions = true;
        self.principals.columns.apply_to(&mut table);
        table.caption = "Access by principal";
        table.framed = false;
        if rows.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(
                if self.principals.list.has_filters() {
                    "No system principals match this search or these filters."
                } else {
                    "No system principals are installed."
                },
            )));
        }
        let form = self.principals.list.filters_form();
        // The search box carries the one line that explains the tab: there is
        // no heading to hang it under, and the tab's guidance lives in the tab.
        let mut search = ToolbarControl::search(
            "automation-principal-search",
            "search",
            "Search system principals",
            &form["search"],
            "Search by name, capability or access",
        );
        search.hint =
            "A system principal is a named identity, not a person, that automatic jobs run as."
                .into();
        let mut toolbar = FilterToolbar::new(
            "automation-principal-filters",
            vec![
                search,
                ToolbarControl::select(
                    "automation-principal-filter",
                    "principal",
                    "System principal",
                    form.get("principal")
                        .map(String::as_str)
                        .unwrap_or_default(),
                    self.principals.principal_choices()?,
                ),
                ToolbarControl::select(
                    "automation-access-filter",
                    "access",
                    "Access",
                    form.get("access").map(String::as_str).unwrap_or_default(),
                    vec![
                        Choice::new("All access", ""),
                        Choice::new("Granted (default)", "granted-default"),
                        Choice::new("Denied (default)", "not-granted-default"),
                        Choice::new("Granted", "granted"),
                        Choice::new("Denied", "denied"),
                    ],
                ),
            ],
        );
        toolbar.event = "principal-filters";
        let mut body = render(toolbar)?;
        body.push(&render(Card {
            id: "automation-principals-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok(body)
    }

    pub(super) async fn principal_dialog(&self) -> Result<Html> {
        let Some(review) = &self.principals.pending else {
            return Ok(Html::EMPTY);
        };
        let next_rule = text(&review.facts["rule"]);
        let current_rule = text(&review.facts["current_rule"]);
        let currently_granted = review.facts["currently_granted"] == true;
        let next_granted = next_rule != "deny" && review.facts["default_granted"] == true;
        let capability = text(&review.facts["capability"]);
        let capability_name = bilibi_authz::vocabulary()?.capability_name(capability);
        let current_companies: Vec<&str> = review.facts["current_company_names"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let cleared = next_rule != "allow" && !current_companies.is_empty();
        let companies_fact = if current_companies.is_empty() {
            "None".to_owned()
        } else if cleared {
            format!("{} — cleared by this change", current_companies.join(", "))
        } else {
            current_companies.join(", ")
        };
        let (title, confirm_label, working_label, confirm_variant, description) = match next_rule {
            "deny" => (
                "Deny system principal access?",
                "Deny",
                "Denying…",
                if currently_granted {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Primary
                },
                if cleared {
                    "This blocks access for this tenant and clears the named companies listed below."
                } else {
                    "This blocks access for this tenant."
                },
            ),
            "clear" => (
                "Use default access?",
                "Use default",
                "Using default…",
                if currently_granted && cleared {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Primary
                },
                if cleared {
                    "This removes the named companies listed below and uses the default for this tenant."
                } else {
                    "This removes the saved access and uses the default for this tenant."
                },
            ),
            _ => (
                "Grant system principal access?",
                "Grant",
                "Granting…",
                ButtonVariant::Primary,
                "This lets the principal act for this tenant.",
            ),
        };
        let facts = render(Facts {
            id: "principal-review-facts",
            items: vec![
                fact(
                    "Principal",
                    &words::principal(text(&review.facts["principal"])),
                ),
                Fact {
                    title: "Capability",
                    id: "",
                    value: render(CapabilityCell {
                        label: &capability_name,
                        key: capability,
                        compact: false,
                    })?,
                },
                fact(
                    "Access now",
                    words::access_word(current_rule, currently_granted),
                ),
                fact(
                    "Access after this change",
                    words::access_word(next_rule, next_granted),
                ),
                fact("Named companies", &companies_fact),
            ],
        })?;
        let actions = render(DialogActions {
            parts: vec![
                render(Button {
                    id: "principal-review-cancel",
                    event: "cancel-principal",
                    body: Html::text("Cancel"),
                    ..Button::default()
                })?,
                render(Button {
                    id: "principal-review-confirm",
                    event: "confirm-principal",
                    body: Html::text(confirm_label),
                    working: working_label,
                    variant: confirm_variant,
                    ..Button::default()
                })?,
            ],
        })?;
        let body = render(DialogBody {
            parts: vec![facts, actions],
        })?;
        render(Modal {
            id: "principal-review",
            title,
            cancel_event: "cancel-principal",
            description,
            role: "alertdialog",
            flash: Some(FlashMap {
                error: &review.error,
                ..NO_FLASH
            }),
            body,
            ..Modal::default()
        })
    }
}
