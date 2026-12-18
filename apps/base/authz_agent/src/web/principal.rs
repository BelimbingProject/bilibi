//! The installed-principal section of the shared automation administration page.
use super::{words, *};
use crate::principals::{LIST, SET};
use bilibi_database::Db;
use bilibi_ui::{Fact, Facts, Modal, RowMode};

#[derive(Template)]
#[template(
    source = "{% import \"components.html\" as ui %}{% call ui::cluster(parts=parts) %}{% endcall %}",
    ext = "html"
)]
struct Actions {
    parts: Vec<Html>,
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
    source = "<div class=\"flex flex-wrap justify-end gap-2\">{% for part in parts %}{{ part|safe }}{% endfor %}</div>",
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

pub(super) struct PrincipalState {
    columns: ListColumns,
    pending: Option<Review>,
}
impl PrincipalState {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            columns: ListColumns::mount(
                "automation-principals",
                vec![
                    BuiltinColumn::new("principal", "System principal"),
                    BuiltinColumn::new("capability", "Declared capability"),
                    BuiltinColumn::new("rule", "Stored rule"),
                    BuiltinColumn::new("companies", "Named companies"),
                    BuiltinColumn::new("effective", "Effective access"),
                    BuiltinColumn::new("actions", "Actions"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            pending: None,
        })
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
            "principals-grid" => {
                if matches!(
                    self.principals.columns.handle(
                        &params::string_values_checked(value, params::FIELD_LIMIT)
                            .map_err(Error::refused)?
                    ),
                    ColumnsOutcome::Sort(_)
                ) {
                    return Err(Error::Invalid);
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
                match self.pages.contracts.preview(request.db, &call, input.clone()).await {
                    Ok(reply) if reply["valid"] == true => {
                        let facts = reply["results"][0]["preview"]["result"].clone();
                        self.pending = None;
                        self.principals.pending = Some(Review { input, facts, error:String::new() });
                    }
                    Err(ContractError::Backend(error @ (Error::Unauthorized | Error::StepUpRequired { .. }))) => return Err(error),
                    _ => self.flash(StatusKind::Error, "Access changed or you do not have permission. Refresh and review it again."),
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
                    Err(_) => {
                        if let Some(review) = self.principals.pending.as_mut() {
                            review.error = "Access changed or you do not have permission. Cancel and review the current access again.".into();
                        }
                    }
                }
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub(super) async fn principal_card(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        search: &str,
    ) -> Result<Html> {
        let reply = self
            .pages
            .contracts
            .read(db, scope, LIST, &json!({}))
            .await
            .map_err(backend)?;
        let compact = self.principals.columns.mode() == RowMode::Compact;
        let mut rows = Vec::new();
        for item in reply["result"]["entries"].as_array().into_iter().flatten() {
            let principal = text(&item["principal"]);
            let capability = text(&item["capability"]);
            let principal_name = words::principal(principal);
            let capability_name =
                words::capability_label(capability, text(&item["capability_description"]));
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
            let companies_text = if company_names.is_empty() {
                "—".to_owned()
            } else {
                company_names.join(", ")
            };
            if !search.is_empty()
                && ![
                    principal,
                    capability,
                    &principal_name,
                    &capability_name,
                    &companies_text,
                ]
                .iter()
                .any(|value| value.to_lowercase().contains(search))
            {
                continue;
            }
            let current = text(&item["rule"]);
            let mut actions = Vec::new();
            for (rule, label, permission) in [
                ("allow", "Grant", "can_allow"),
                ("deny", "Deny", "can_deny"),
                ("clear", "Clear rule", "can_clear"),
            ] {
                if rule == current || item[permission] != true {
                    continue;
                }
                let label = if rule == "clear" && current == "allow" && item["standing"] != true {
                    "Withdraw"
                } else {
                    label
                };
                let value = token(principal, capability, rule, current, &company_ids);
                actions.push(render(Button {
                    event: "request-principal",
                    name: "change",
                    value: &value,
                    variant: if rule == "allow" {
                        ButtonVariant::Secondary
                    } else {
                        ButtonVariant::Danger
                    },
                    body: Html::text(label),
                    ..Button::default()
                })?);
            }
            let actions = if actions.is_empty() {
                Html::text("No permitted changes.")
            } else {
                render(Actions { parts: actions })?
            };
            let effective =
                words::effective(item["granted"] == true, item["standing"] == true, current);
            let capability_cell = render(CapabilityCell {
                label: &capability_name,
                key: capability,
                compact,
            })?;
            rows.push(
                FlexRow::new(format!("{principal}:{capability}"))
                    .slot("principal", Html::text(&principal_name))
                    .slot("capability", capability_cell)
                    .slot("rule", Html::text(words::rule(current)))
                    .slot("companies", Html::text(&companies_text))
                    .slot("effective", Html::text(effective))
                    .slot("actions", actions),
            );
        }
        self.principals.columns.load(&rows, |row| row.key.clone());
        let mut table = FlexTable::new(
            "automation-principals",
            self.principals.columns.flex_columns(),
            rows,
        );
        table.event = "principals-grid";
        table.zoom = self.principals.columns.zoom;
        table.suggestions = self.principals.columns.flex_suggestions();
        table.caption = "Installed system principal access";
        table.framed = false;
        table.empty = Some(TableEmpty::Content(Html::text(
            "No installed system principals match this search.",
        )));
        let mut body = render(SectionHeading {
            id: "automation-principals-heading",
            title: "System principals",
            description:
                "Deny blocks access. Clear a saved rule to use the installation's default.",
            ..SectionHeading::default()
        })?;
        body.push(&render(table)?);
        render(Card {
            id: "automation-principals-card",
            body,
            ..Card::default()
        })
    }

    pub(super) async fn principal_dialog(&self) -> Result<Html> {
        let Some(review) = &self.principals.pending else {
            return Ok(Html::EMPTY);
        };
        let next_rule = text(&review.facts["rule"]);
        let current_rule = text(&review.facts["current_rule"]);
        let standing = review.facts["standing"] == true;
        let currently_granted = review.facts["currently_granted"] == true;
        let capability = text(&review.facts["capability"]);
        let capability_name =
            words::capability_label(capability, text(&review.facts["capability_description"]));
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
                ButtonVariant::Danger,
                if cleared {
                    "This blocks access for this tenant and clears the named companies listed below."
                } else {
                    "This blocks access for this tenant, even if it is granted by default."
                },
            ),
            "clear" if current_rule == "allow" && !standing => (
                "Withdraw system principal access?",
                "Withdraw",
                "Withdrawing…",
                ButtonVariant::Danger,
                if cleared {
                    "This withdraws access for this tenant and clears the named companies listed below."
                } else {
                    "This withdraws access for this tenant."
                },
            ),
            "clear" => (
                "Clear saved rule?",
                "Clear rule",
                "Clearing…",
                if cleared {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Primary
                },
                if cleared {
                    "This clears the saved rule and removes the named companies listed below."
                } else if standing {
                    "This clears the saved rule and restores default access for this tenant."
                } else {
                    "This clears the saved rule and uses the installation's default."
                },
            ),
            _ => (
                "Grant system principal access?",
                "Grant",
                "Granting…",
                ButtonVariant::Primary,
                "This grants access for this tenant.",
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
                fact("Stored rule", words::rule(current_rule)),
                fact("New rule", words::rule(next_rule)),
                fact("Named companies", &companies_fact),
                fact(
                    "Effective access now",
                    words::effective(currently_granted, standing, current_rule),
                ),
                fact(
                    "Granted by default",
                    if standing {
                        "Yes. Clearing a saved rule restores default access."
                    } else {
                        "No"
                    },
                ),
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
