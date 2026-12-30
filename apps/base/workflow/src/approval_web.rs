//! Shared approval pages extend the Workflow reference page using Base UI.
//! Every business event calls a statically declared owner operation contract.
use crate::approval_dialog::{refusal, Dialog};
use crate::approval_reads::{decode_cursor, encode_cursor};
use crate::*;
use askama::Template;
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_database::{Db, Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{page::*, *};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

bilibi_table_columns::table_columns! { "base/workflow",
    static COVER = bilibi_table_columns::TableColumns::new("base_workflow_approval_delegations")
        .labels(&[("case_key", "For approvals of"), ("revoked_at", "Ended early")])
        .references(&[
            ("company_id", "companies"),
            ("delegate", "users"),
            ("grantor", "users"),
            ("issuer", "users"),
        ])
        .shown(&[
            ("delegate", "requester"),
            ("starts_at", "submitted"),
            ("ends_at", "due"),
        ]);
    static EXCEPTIONS = bilibi_table_columns::TableColumns::new("base_workflow_control_exceptions")
        .labels(&[
            ("agent_connection", "AI connection"),
            ("case_key", "Kind of approval"),
            ("impersonator", "Signed in as them"),
            ("subject_type", "Record kind"),
        ])
        .references(&[
            ("agent_connection", "core_agent_connections"),
            ("company_id", "companies"),
            ("impersonator", "users"),
        ])
        .shown(&[
            ("id", "request"),
            ("company_id", "company"),
            ("subject_id", "record"),
            ("created_at", "created"),
            ("kind", "requester"),
            ("control_reference", "control"),
            ("reason", "stage"),
        ])
        .exclude(&[("decision_id", "An internal key of the program")]);
    static REQUESTS = bilibi_table_columns::TableColumns::new("base_workflow_approval_requests")
        .labels(&[
            ("activated_at", "Reached this stage"),
            ("case_key", "Kind of approval"),
            ("prior_request", "Sent again after request"),
            ("subject_id", "Record ID"),
            ("subject_type", "Record kind"),
        ])
        .references(&[("company_id", "companies")])
        .shown(&[
            ("company_id", "company"),
            ("initiator", "requester"),
            ("stage_index", "stage"),
            ("submitted_at", "submitted"),
        ])
        .exclude(&[
            ("policy_id", "An internal key of the program"),
            ("routing_version", "An internal key of the program"),
            ("run_id", "An internal key of the program"),
        ]);
}
pub(crate) const SERVICE: &str = "base/workflow.approval-pages";
pub(crate) const VIEW: &str = "workflow.approvals.view";
#[derive(Clone)]
pub(crate) struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: std::sync::Arc<bilibi_grid::PageViews>,
    pub engine: Arc<Engine>,
    pub contracts: Arc<PageContracts>,
    pub parties: Arc<bilibi_tenancy::PartyProofs>,
    pub directory: Arc<bilibi_principal_directory::PrincipalDirectory>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
}
#[derive(Template)]
#[template(path = "approvals.html")]
struct View<'a> {
    variant: PageVariant,
    title: &'a str,
    tabs: Html,
    timezone_request: Option<&'a str>,
    record: Option<String>,
    parts: Vec<Html>,
    dialog: Html,
    flash: FlashMap<'a>,
}
#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::stack(parts=parts) %}{% endcall %}"#,
    ext = "html"
)]
struct Stack {
    parts: Vec<Html>,
}
pub(super) fn render(t: impl Template) -> Result<Html> {
    Html::render(&t).map_err(|_| Error::Internal)
}
pub(super) fn button(label: &str, event: &str, name: &str, value: &str) -> Result<Html> {
    button_variant(ButtonVariant::Secondary, label, event, name, value)
}
pub(super) fn button_variant(
    variant: ButtonVariant,
    label: &str,
    event: &str,
    name: &str,
    value: &str,
) -> Result<Html> {
    render(Button {
        variant,
        button_type: if event.is_empty() { "" } else { "button" },
        event,
        name,
        value,
        body: Html::text(label),
        ..Button::default()
    })
}
fn link(label: &str, url: &str) -> Result<Html> {
    render(Button {
        href: url,
        body: Html::text(label),
        ..Button::default()
    })
}
pub(super) fn field(name: &str, label: &str, value: &str) -> Field {
    Field::named(name).label(label).value(value)
}
pub(super) fn select(name: &str, label: &str, value: &str, choices: Vec<Choice>) -> Field {
    field(name, label, value)
        .kind(InputKind::Select)
        .options(choices)
}
pub(super) fn choices(pairs: &[(&str, &str)]) -> Vec<Choice> {
    pairs
        .iter()
        .map(|(label, value)| Choice::from((*label, *value)))
        .collect()
}
fn value(event: &Value, key: &str) -> String {
    event
        .get(key)
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|v| v.to_string()))
        })
        .unwrap_or_default()
}
fn fields(event: &Value) -> HashMap<String, String> {
    event
        .as_object()
        .into_iter()
        .flatten()
        .map(|(k, _)| {
            let name = k
                .strip_prefix("form[")
                .and_then(|k| k.strip_suffix(']'))
                .unwrap_or(k);
            (name.to_owned(), value(event, k))
        })
        .collect()
}
pub(super) fn form(
    id: &str,
    event: &str,
    fields: Vec<Field>,
    action: Html,
    change: bool,
) -> Result<Html> {
    render(Form {
        id,
        event,
        change,
        body: fields
            .into_iter()
            .map(render)
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .collect(),
        actions: action,
        ..Form::default()
    })
}
#[derive(Default)]
struct CoverDraft {
    delegate: String,
    starts: String,
    ends: String,
}

pub(super) struct State {
    pages: Pages,
    mode: &'static str,
    workspace: bool,
    id: Option<i64>,
    list: ListState,
    columns: KeptColumns,
    pub(super) routes: Vec<Choice>,
    companies: Vec<Choice>,
    /// The company a rules or cover form writes, the desk when it is reachable.
    work_company: Option<i64>,
    cases: Vec<ApprovalCase>,
    any_delegable_case: bool,
    selected: String,
    items: Vec<ApprovalItem>,
    exceptions: Vec<ApprovalException>,
    cover: Vec<Value>,
    next: Option<PendingCursor>,
    exception_next: Option<i64>,
    detail: Option<ApprovalItem>,
    /// The request closed or changed, rather than not being theirs to decide.
    changed: bool,
    history: Option<ApprovalHistory>,
    pub(super) policy: Option<ApprovalPolicy>,
    pub(super) policy_id: i64,
    pub(super) optional: bool,
    dialog: Option<Dialog>,
    reason: String,
    /// The line under the dialog's 2FA code after a refused submit.
    step_up_error: String,
    /// The dialog's next step is 2FA setup, which leaves the page.
    leaves_page: bool,
    flash: Option<(StatusKind, String)>,
    pub(super) error: String,
    browser_zone: Option<String>,
    cover_zone: Option<String>,
    cover_draft: CoverDraft,
    timezone_request: String,
    email_pref: Option<crate::approval_email::EmailPreferenceView>,
}
impl State {
    fn new(pages: &Pages, req: &PageRequest<'_, Scope>) -> Result<Self> {
        let mut spec = ListSpec {
            page_sizes: vec![25, 50, 100],
            default_page_size: 25,
            ..ListSpec::default()
        };
        for key in ["company", "case", "cursor", "overdue"] {
            spec.filters
                .insert(key.into(), bilibi_ui::list_state::Filter::string(""));
        }
        // columns: COVER, EXCEPTIONS, REQUESTS
        let mut columns = ListColumns::mount(
            "approval-rows",
            match req.operation {
                "exceptions" => vec![
                    BuiltinColumn::new("request", "Exception"),
                    BuiltinColumn::new("company", "Company"),
                    BuiltinColumn::new("record", "Record"),
                    BuiltinColumn::new("actor", "Raised by"),
                    BuiltinColumn::new("created", "Raised"),
                    BuiltinColumn::new("requester", "Control"),
                    BuiltinColumn::new("control", "Control reference"),
                    BuiltinColumn::new("reviewer", "Reviewed by"),
                    BuiltinColumn::new("review_note", "Review note"),
                    BuiltinColumn::new("reviewed", "Review"),
                    BuiltinColumn::new("stage", "Reason"),
                ],
                "cover" => vec![
                    BuiltinColumn::new("request", "Cover"),
                    BuiltinColumn::new("requester", "Cover account"),
                    BuiltinColumn::new("submitted", "From"),
                    BuiltinColumn::new("due", "Until"),
                    BuiltinColumn::new("stage", "Status"),
                ],
                _ => vec![
                    BuiltinColumn::new("request", "Request"),
                    BuiltinColumn::new("company", "Company"),
                    BuiltinColumn::new("requester", "Requester"),
                    BuiltinColumn {
                        kind: ColumnType::Decimal,
                        ..BuiltinColumn::new("amount", "Amount").right()
                    },
                    BuiltinColumn::new("stage", "Waiting stage"),
                    BuiltinColumn::new("submitted", "Submitted"),
                    BuiltinColumn::new("due", "Due"),
                    BuiltinColumn::new("cover", "Covering for"),
                ],
            },
        )
        .map_err(|_| Error::Internal)?;
        if req.operation == "exceptions" {
            columns.set_defaults(&[
                "record",
                "requester",
                "actor",
                "created",
                "reviewed",
                "stage",
            ]);
        }
        // Each list of this page keeps its own columns.
        let columns = KeptColumns::later(
            pages.views.clone(),
            &format!("base-workflow-{}", req.operation),
            columns,
            &Default::default(),
        );
        Ok(Self {
            pages: pages.clone(),
            mode: req.operation,
            workspace: req.framed,
            id: req.path.get("id").and_then(|v| v.parse().ok()),
            list: ListState::parse(req.query, spec.shared().map_err(|_| Error::Internal)?)
                .map_err(|_| Error::Invalid)?,
            columns,
            routes: vec![],
            companies: vec![],
            work_company: None,
            cases: vec![],
            any_delegable_case: false,
            selected: String::new(),
            items: vec![],
            exceptions: vec![],
            cover: vec![],
            next: None,
            exception_next: None,
            detail: None,
            changed: false,
            history: None,
            policy: None,
            policy_id: 0,
            optional: false,
            dialog: None,
            reason: String::new(),
            step_up_error: String::new(),
            leaves_page: false,
            flash: None,
            error: String::new(),
            browser_zone: None,
            cover_zone: None,
            cover_draft: CoverDraft::default(),
            timezone_request: uuid::Uuid::new_v4().to_string(),
            email_pref: None,
        })
    }
    fn heading(&self) -> &'static str {
        match self.mode {
            "detail" => "Approval request",
            _ => "Approvals",
        }
    }
    fn variant(&self) -> PageVariant {
        match self.mode {
            "rules" => PageVariant::Form,
            "detail" => PageVariant::Detail,
            _ => PageVariant::List,
        }
    }
    pub(super) fn selected_case(&self) -> Result<ApprovalCase> {
        self.cases
            .iter()
            .find(|c| c.key == self.selected)
            .copied()
            .ok_or(Error::NotFound)
    }
    async fn load(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        self.error.clear();
        self.items.clear();
        self.exceptions.clear();
        self.detail = None;
        self.changed = false;
        self.history = None;
        let client = db.get().await?;
        bilibi_authz::authorize_key(&**client, scope, VIEW).await?;
        self.cases.clear();
        self.any_delegable_case = false;
        let mut keys = vec![VIEW];
        for (_, case) in self.pages.engine.registry.approval_cases.values() {
            keys.push(case.policy_capability);
            keys.push(case.review_capability);
            keys.extend(case.decisions.iter().map(|action| action.capability));
        }
        keys.sort_unstable();
        keys.dedup();
        let named = self
            .pages
            .parties
            .work_organisations(&**client, scope, &keys)
            .await?;
        let allowed: Vec<i64> = named.iter().map(|company| company.id.get()).collect();
        self.companies =
            std::iter::once(Choice::from(("All companies", "")))
                .chain(named.iter().map(|company| {
                    Choice::from((company.name.as_str(), company.id.get().to_string()))
                }))
                .collect();
        let picked = self
            .list
            .filters
            .get("company")
            .and_then(|value| value.parse().ok())
            .or_else(|| scope.current_company().map(|company| company.get()))
            .filter(|id| allowed.contains(id));
        let sole = match allowed.as_slice() {
            [only] => Some(*only),
            _ => None,
        };
        self.work_company = picked.or(sole);
        let company = if matches!(self.mode, "rules" | "cover") {
            self.work_company
        } else {
            self.list
                .filters
                .get("company")
                .and_then(|value| value.parse().ok())
                .filter(|id| allowed.contains(id))
        };
        for (_, case) in self.pages.engine.registry.approval_cases.values() {
            if case.delegation {
                self.any_delegable_case = true;
            }
            let allowed = if self.mode == "rules" {
                bilibi_authz::decide(&**client, scope, case.policy_capability)
                    .await?
                    .allowed
            } else if self.mode == "exceptions" {
                bilibi_authz::decide(&**client, scope, case.review_capability)
                    .await?
                    .allowed
            } else {
                let held = bilibi_authz::effective_capabilities(&**client, scope).await?;
                case.decisions.iter().any(|a| held.contains(a.capability))
            };
            if allowed && (self.mode != "cover" || case.delegation) {
                self.cases.push(*case);
            }
        }
        db.release();
        if self.selected.is_empty() {
            self.selected = self
                .list
                .filters
                .get("case")
                .cloned()
                .filter(|c| !c.is_empty())
                .or_else(|| self.cases.first().map(|c| c.key.into()))
                .unwrap_or_default();
        }
        self.routes = choices(&[("Anyone with approval permission", "capability")]);
        if matches!(self.mode, "rules" | "cover") {
            if let Ok(case) = self.selected_case() {
                let client = db.get().await?;
                let mut accounts = Vec::new();
                for action in case.decisions {
                    let mut after = 0_i64;
                    loop {
                        let page = bilibi_authz::holder_page(
                            &**client,
                            scope,
                            after,
                            action.capability,
                            100,
                        )
                        .await?;
                        for id in &page {
                            after = *id;
                            if self
                                .pages
                                .engine
                                .authentication
                                .account_identity(&**client, scope, *id)
                                .await
                                .is_ok_and(|identity| {
                                    identity.kind == bilibi_tenancy::AccountKind::Staff
                                })
                            {
                                accounts.push(*id);
                            }
                        }
                        if page.len() < 100 || accounts.len() >= 500 {
                            break;
                        }
                    }
                }
                accounts.sort();
                accounts.dedup();
                let principals = accounts
                    .iter()
                    .map(|id| {
                        bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            *id,
                        )
                        .map_err(|_| Error::Invalid)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let names = self
                    .pages
                    .directory
                    .rank(
                        &**client,
                        scope,
                        &principals,
                        &bilibi_principal_directory::Query::default(),
                    )
                    .await
                    .map_err(|_| Error::Internal)?;
                for principal in principals {
                    self.routes.push(Choice::from((
                        format!("Account · {}", names.label(principal)),
                        format!("person:{}", principal.id()),
                    )));
                }
                if self.mode == "rules" {
                    let mut after = 0_i64;
                    loop {
                        let page = bilibi_authz::role_page(&**client, scope, after, 100).await?;
                        for role in &page {
                            after = role.id;
                            self.routes.push(Choice::from((
                                format!("Role · {}", role.name),
                                format!("role:{}", role.id),
                            )));
                        }
                        if page.len() < 100 || self.routes.len() >= 1000 {
                            break;
                        }
                    }
                    for key in case.relationships {
                        self.routes.push(Choice::from((
                            format!("Reporting relationship · {key}"),
                            format!("relationship:{key}"),
                        )));
                    }
                }
            }
        }
        let result = match self.mode {
            "rules" => {
                if let (Some(company), Ok(case)) = (company, self.selected_case()) {
                    self.optional = self.pages.engine.approval_is_optional(case.key)?;
                    match self
                        .pages
                        .engine
                        .editor_policy(db, scope, &case, company)
                        .await
                    {
                        Ok((id, policy)) => {
                            // Keep a draft fenced to the version the editor actually saw.
                            if self.policy.is_none() {
                                self.policy_id = id;
                                self.policy = Some(policy);
                            }
                            Ok(())
                        }
                        Err(e) => {
                            self.policy = None;
                            Err(e)
                        }
                    }
                } else {
                    self.policy = None;
                    Ok(())
                }
            }
            "detail" => {
                let id = self.id.ok_or(Error::Invalid)?;
                match self
                    .pages
                    .engine
                    .approval_page_history(
                        db,
                        scope,
                        id,
                        self.list
                            .filters
                            .get("cursor")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0),
                        100,
                    )
                    .await
                {
                    Ok(history) => {
                        self.history = Some(history);
                        match self.pages.engine.approval_detail(db, scope, id).await {
                            Ok(item) => self.detail = Some(item),
                            Err(Error::Refused(reason)) => self.error = reason,
                            Err(error) => self.changed = error.is_conflict(),
                        }
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            }
            "exceptions" => {
                let after = self
                    .list
                    .filters
                    .get("cursor")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                self.pages
                    .engine
                    .approval_exceptions(
                        db,
                        scope,
                        after,
                        self.list.page_size as i64,
                        company,
                        None,
                        false,
                    )
                    .await
                    .map(|(items, next)| {
                        self.exceptions = items;
                        self.exception_next = next;
                    })
            }
            "cover" => {
                if let (Some(company), Ok(case)) = (company, self.selected_case()) {
                    self.cover = self
                        .pages
                        .engine
                        .approval_delegations(db, scope, case.key, company, 0, 100)
                        .await?;
                }
                Ok(())
            }
            _ => {
                self.email_pref = self
                    .pages
                    .engine
                    .approval_email_preference(db, scope)
                    .await
                    .ok();
                let after = self
                    .list
                    .filters
                    .get("cursor")
                    .and_then(|v| decode_cursor(v));
                self.pages
                    .engine
                    .my_approvals(
                        db,
                        scope,
                        &ApprovalQuery {
                            limit: self.list.page_size as i64,
                            after,
                            company: self
                                .list
                                .filters
                                .get("company")
                                .and_then(|v| v.parse().ok()),
                            case: self
                                .list
                                .filters
                                .get("case")
                                .filter(|v| !v.is_empty())
                                .cloned(),
                            overdue: self
                                .list
                                .filters
                                .get("overdue")
                                .is_some_and(|v| v == "true"),
                        },
                    )
                    .await
                    .map(|page| {
                        self.items = page.entries;
                        self.next = page.next_cursor;
                    })
            }
        };
        if let Err(error) = result {
            if matches!(&error, Error::Unauthorized) {
                return Err(error);
            }
            self.error = match error {
                Error::NotFound if self.mode == "detail" => {
                    "This approval request does not exist.".into()
                }
                Error::Refused(reason) => reason,
                Error::Forbidden => forbidden("view these approvals"),
                _ => "Approvals could not be loaded. Reload the page.".into(),
            };
        }
        self.columns.load(&self.items, |i| i.request.id.to_string());
        Ok(())
    }
    fn cover_timezone(&self, display: &bilibi_datetime::DisplayContext) -> Option<String> {
        if display.mode == bilibi_datetime::Mode::Local && self.browser_zone.is_none() {
            return None;
        }
        Some(
            display
                .clock(self.browser_zone.as_deref(), jiff::Timestamp::now())
                .timezone,
        )
    }

    async fn body(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.columns.ready(db, scope).await?;
        let (table, ids): (&'static bilibi_table_columns::TableColumns, Vec<i64>) = match self.mode
        {
            "cover" => {
                let ids = self.cover.iter().filter_map(|cover| cover["id"].as_i64());
                (&COVER, ids.collect())
            }
            "exceptions" => {
                let ids = self.exceptions.iter().map(|item| item.id);
                (&EXCEPTIONS, ids.collect())
            }
            _ => {
                let ids = self.items.iter().map(|item| item.request.id);
                (&REQUESTS, ids.collect())
            }
        };
        table.load(db, scope, &mut self.columns, ids).await?;
        let tabs = render(Tabs {
            id: "approval-tabs",
            label: "Approval pages",
            tabs: [
                ("Waiting for me", "/workflow/approvals", "inbox"),
                ("Approval rules", "/workflow/approval-rules", "rules"),
                ("Approval cover", "/workflow/approval-cover", "cover"),
                (
                    "Approval exceptions",
                    "/workflow/approval-exceptions",
                    "exceptions",
                ),
            ]
            .into_iter()
            .map(|(label, href, mode)| Tab::link(href, label, self.mode == mode))
            .collect(),
            ..Tabs::default()
        })?;
        let mut parts = Vec::new();
        if !self.error.is_empty() && self.dialog.is_none() {
            parts.push(render(Alert {
                kind: StatusKind::Error,
                id: "approval-error",
                body: Html::text(&self.error),
                ..Alert::default()
            })?);
            if self.mode == "detail" && self.history.is_none() {
                parts.push(link("Open Waiting for me", "/workflow/approvals")?);
            }
        }
        match self.mode {
            "rules" => parts.extend(self.policy_parts()?),
            "cover" => {
                let client = db.get().await?;
                let locale = self
                    .pages
                    .locales
                    .resolve(&**client, scope, None)
                    .await?
                    .locale;
                let display = self
                    .pages
                    .display
                    .display(&**client, scope, None, locale)
                    .await?;
                if self.cover_zone.is_none() {
                    self.cover_zone = self.cover_timezone(&display);
                }
                if !self.cases.is_empty() {
                    if let Some(zone) = &self.cover_zone {
                        parts.push(form(
                            "cover-form",
                            "cover_review",
                            vec![
                                self.company_field(),
                                self.case_field(),
                                select(
                                    "delegate",
                                    "Cover account",
                                    &self.cover_draft.delegate,
                                    std::iter::once(Choice::from(("Choose a person", "")))
                                        .chain(
                                            self.routes
                                                .iter()
                                                .filter(|c| {
                                                    c.value.starts_with("person:")
                                                        && c.value
                                                            != format!("person:{}", scope.user())
                                                })
                                                .map(|c| {
                                                    Choice::from((
                                                        c.label.clone(),
                                                        c.value
                                                            .trim_start_matches("person:")
                                                            .to_owned(),
                                                    ))
                                                }),
                                        )
                                        .collect(),
                                ),
                                field(
                                    "starts",
                                    &format!("From ({zone})"),
                                    &self.cover_draft.starts,
                                )
                                .kind(InputKind::DatetimeLocal),
                                field("ends", &format!("Until ({zone})"), &self.cover_draft.ends)
                                    .kind(InputKind::DatetimeLocal),
                            ],
                            button("Review cover", "", "", "")?,
                            false,
                        )?);
                    } else {
                        parts.push(Html::text(
                            "Reload the page if your time zone does not appear.",
                        ));
                    }
                }
                let principals = self
                    .cover
                    .iter()
                    .filter_map(|c| c["delegate"].as_i64())
                    .map(|id| {
                        bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            id,
                        )
                        .map_err(|_| Error::Invalid)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let names = self
                    .pages
                    .directory
                    .rank(
                        &**client,
                        scope,
                        &principals,
                        &bilibi_principal_directory::Query::default(),
                    )
                    .await
                    .map_err(|_| Error::Internal)?;
                let mut rows = Vec::new();
                for cover in &self.cover {
                    let id = cover["id"].as_i64().ok_or(Error::Invalid)?;
                    let mut row = FlexRow::new(id.to_string())
                        .cell("request", Cell::text(format!("Cover #{id}")))
                        .cell(
                            "requester",
                            Cell::text(
                                names.label(
                                    bilibi_principal_directory::PrincipalRef::new(
                                        bilibi_principal_directory::PrincipalKind::User,
                                        cover["delegate"].as_i64().ok_or(Error::Invalid)?,
                                    )
                                    .map_err(|_| Error::Invalid)?,
                                ),
                            ),
                        );
                    row = row.cell(
                        "stage",
                        Cell::text(if cover["revoked"] == true {
                            "Ended"
                        } else {
                            "Scheduled or active"
                        }),
                    );
                    for (key, column) in [("starts", "submitted"), ("ends", "due")] {
                        if let Some(at) = cover[key]
                            .as_str()
                            .and_then(|s| s.parse::<jiff::Timestamp>().ok())
                        {
                            let r = display.render(
                                at,
                                bilibi_datetime::Format::DateTime,
                                bilibi_datetime::Precision::Minute,
                            );
                            row = row.cell(
                                column,
                                Cell::instant(Instant::new(
                                    &r.iso,
                                    &r.text,
                                    &r.company,
                                    &r.utc,
                                    r.mode.as_str(),
                                )),
                            );
                        }
                    }
                    if cover["revoked"] != true {
                        row.actions =
                            button("End cover", "cover_end", "delegation", &id.to_string())?;
                    }
                    rows.push(row);
                }
                parts.push(self.table(rows, "Approval cover")?);
            }
            "detail" => {
                if let Some(history) = &self.history {
                    let request = &history.request;
                    let mut record = vec![Html::text(&format!(
                        "Request #{} · {} · Revision {}",
                        request.id,
                        approval_state(&request.state),
                        request.revision
                    ))];
                    if let Some(prior) = request.prior_request {
                        record.push(link(
                            "Previous approval",
                            &format!("/workflow/approvals/{prior}"),
                        )?);
                    }
                    record.push(link("Request details", &history.owner_url)?);
                    parts.push(render(Cluster { parts: record })?);
                    if !history.summary.is_empty() {
                        if request.decided() {
                            parts.push(render(SectionHeading {
                                title: "Current record",
                                ..SectionHeading::default()
                            })?);
                        }
                        let client = db.get().await?;
                        let locale = self
                            .pages
                            .locales
                            .resolve(&**client, scope, None)
                            .await?
                            .locale;
                        let display = self
                            .pages
                            .display
                            .display(&**client, scope, None, locale)
                            .await?;
                        let items = history
                            .summary
                            .iter()
                            .enumerate()
                            .map(|(index, item)| {
                                let value = if let Ok(at) = item.value.parse::<jiff::Timestamp>() {
                                    let rendered = display.render(
                                        at,
                                        bilibi_datetime::Format::DateTime,
                                        bilibi_datetime::Precision::Minute,
                                    );
                                    let instant = Instant::new(
                                        &rendered.iso,
                                        &rendered.text,
                                        &rendered.company,
                                        &rendered.utc,
                                        rendered.mode.as_str(),
                                    );
                                    render(bilibi_ui::flex_table::InstantView {
                                        id: &format!("approval-summary-{index}"),
                                        instant: &instant,
                                    })?
                                } else {
                                    Html::text(&item.value)
                                };
                                Ok(Fact {
                                    title: &item.label,
                                    value,
                                    ..Fact::default()
                                })
                            })
                            .collect::<Result<Vec<_>>>()?;
                        parts.push(render(Facts {
                            id: "approval-proposal",
                            items,
                        })?);
                    }
                    let mut actions = Vec::new();
                    if let Some(item) = &self.detail {
                        let multiple_seats = item.seats.len() > 1;
                        for seat in &item.seats {
                            let (approve_label, reject_label) = if multiple_seats {
                                let seat_label = item.request.stages[item.request.stage_index]
                                    .seats
                                    .iter()
                                    .find(|s| &s.key == seat)
                                    .map_or(seat.as_str(), |s| s.label.as_str());
                                (
                                    format!("Approve · {seat_label}"),
                                    format!("Reject · {seat_label}"),
                                )
                            } else {
                                ("Approve".to_owned(), "Reject".to_owned())
                            };
                            actions.push(button_variant(
                                ButtonVariant::Primary,
                                &approve_label,
                                "decision",
                                "seat",
                                seat,
                            )?);
                            actions.push(button(&reject_label, "rejection", "seat", seat)?);
                        }
                    }
                    if history.can_recall {
                        actions.push(button("Recall", "recall", "", " ")?);
                    }
                    if !actions.is_empty() {
                        parts.push(render(Cluster { parts: actions })?);
                    }
                    parts.push(render(Cluster {
                        parts: vec![Html::text(&detail_rule_summary(&history.request.stages))],
                    })?);
                    parts.push(
                        crate::approval_history_view::render_history(
                            &self.pages,
                            db,
                            scope,
                            history,
                        )
                        .await?,
                    );
                    if history.next_cursor.is_some() {
                        parts.push(button("More history", "more", "", "")?);
                    }
                }
            }
            "exceptions" => {
                let client = db.get().await?;
                let principals = self
                    .exceptions
                    .iter()
                    .flat_map(|e| [Some(e.actor), e.reviewer, e.impersonator])
                    .flatten()
                    .filter(|id| *id > 0)
                    .map(|id| {
                        bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            id,
                        )
                        .map_err(|_| Error::Invalid)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let names = self
                    .pages
                    .directory
                    .rank(
                        &**client,
                        scope,
                        &principals,
                        &bilibi_principal_directory::Query::default(),
                    )
                    .await
                    .map_err(|_| Error::Internal)?;
                let locale = self
                    .pages
                    .locales
                    .resolve(&**client, scope, None)
                    .await?
                    .locale;
                let display = self
                    .pages
                    .display
                    .display(&**client, scope, None, locale)
                    .await?;
                let name = |id| -> Result<String> {
                    Ok(names.label(
                        bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            id,
                        )
                        .map_err(|_| Error::Invalid)?,
                    ))
                };
                let mut rows = Vec::new();
                for item in &self.exceptions {
                    let mut row = FlexRow::new(item.id.to_string())
                        .cell("request", Cell::text(format!("Exception #{}", item.id)))
                        .cell("company", Cell::text(self.company_label(item.company)))
                        .slot(
                            "record",
                            render(RecordLink {
                                workspace: self.workspace,
                                kind: if item.request.is_some() {
                                    "base/workflow"
                                } else {
                                    self.pages
                                        .engine
                                        .registry
                                        .approval_cases
                                        .get(item.case.as_str())
                                        .ok_or(Error::NotFound)?
                                        .0
                                },
                                record_id: &item.request.unwrap_or(item.subject_id).to_string(),
                                href: &item
                                    .request
                                    .map(|id| format!("/workflow/approvals/{id}"))
                                    .unwrap_or_else(|| item.owner_url.clone()),
                                class: "",
                                body: Html::text(&item.label),
                            })?,
                        )
                        .cell("actor", Cell::text(name(item.actor)?))
                        .cell("control", Cell::text(&item.control_reference))
                        .cell(
                            "reviewer",
                            Cell::text(item.reviewer.map(name).transpose()?.unwrap_or_default()),
                        )
                        .cell(
                            "review_note",
                            Cell::text(item.review_note.as_deref().unwrap_or_default()),
                        )
                        .cell("requester", Cell::text(humanize_kind(&item.kind)))
                        .slot(
                            "reviewed",
                            bilibi_ui::status_badge(
                                if item.reviewed {
                                    BadgeKind::Success
                                } else {
                                    BadgeKind::Warning
                                },
                                if item.reviewed {
                                    "Reviewed"
                                } else {
                                    "Waiting for review"
                                },
                            ),
                        )
                        .cell("stage", Cell::text(&item.reason));
                    if let Ok(at) = item.created_at.parse::<jiff::Timestamp>() {
                        let r = display.render(
                            at,
                            bilibi_datetime::Format::DateTime,
                            bilibi_datetime::Precision::Minute,
                        );
                        row = row.cell(
                            "created",
                            Cell::instant(Instant::new(
                                &r.iso,
                                &r.text,
                                &r.company,
                                &r.utc,
                                r.mode.as_str(),
                            )),
                        );
                    }
                    if item.reviewable {
                        row.actions = button(
                            "Review",
                            "exception_review",
                            "exception",
                            &item.id.to_string(),
                        )?;
                    }
                    rows.push(row);
                }
                parts.push(self.table(rows, "Approval exceptions")?);
                if self.exception_next.is_some() {
                    parts.push(button("More exceptions", "more", "", "")?);
                }
            }
            _ => {
                let filter_value =
                    |key: &str| self.list.filters.get(key).map(String::as_str).unwrap_or("");
                parts.push(render(FilterToolbar::new(
                    "approval-filters",
                    vec![
                        bilibi_ui::lists::ToolbarControl::select(
                            "approval-company",
                            "company",
                            "Company",
                            filter_value("company"),
                            self.companies.clone(),
                        ),
                        bilibi_ui::lists::ToolbarControl::select(
                            "approval-type",
                            "case",
                            "Type",
                            filter_value("case"),
                            std::iter::once(Choice::from(("All types", "")))
                                .chain(self.cases.iter().map(|c| Choice::from((c.label, c.key))))
                                .collect(),
                        ),
                        bilibi_ui::lists::ToolbarControl::select(
                            "approval-due",
                            "overdue",
                            "Due",
                            filter_value("overdue"),
                            choices(&[("All waiting", ""), ("Overdue", "true")]),
                        ),
                    ],
                ))?);
                let client = db.get().await?;
                let mut principals = Vec::new();
                for item in &self.items {
                    principals.push(
                        bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            item.request.initiator,
                        )
                        .map_err(|_| Error::Invalid)?,
                    );
                    if let Some(id) = item.covering_for {
                        principals.push(
                            bilibi_principal_directory::PrincipalRef::new(
                                bilibi_principal_directory::PrincipalKind::User,
                                id,
                            )
                            .map_err(|_| Error::Invalid)?,
                        );
                    }
                }
                let names = self
                    .pages
                    .directory
                    .rank(
                        &**client,
                        scope,
                        &principals,
                        &bilibi_principal_directory::Query::default(),
                    )
                    .await
                    .map_err(|_| Error::Internal)?;
                let locale = self
                    .pages
                    .locales
                    .resolve(&**client, scope, None)
                    .await?
                    .locale;
                let display = self
                    .pages
                    .display
                    .display(&**client, scope, None, locale)
                    .await?;
                let label = |id| {
                    names.label(
                        bilibi_principal_directory::PrincipalRef::new(
                            bilibi_principal_directory::PrincipalKind::User,
                            id,
                        )
                        .expect("stored account"),
                    )
                };
                let mut rows = Vec::new();
                for item in &self.items {
                    let stage = &item.request.stages[item.request.stage_index];
                    let mut row = FlexRow::new(item.request.id.to_string())
                        .slot(
                            "request",
                            render(RecordLink {
                                workspace: self.workspace,
                                kind: "base/workflow",
                                record_id: &item.request.id.to_string(),
                                href: &format!("/workflow/approvals/{}", item.request.id),
                                class: "",
                                body: Html::text(item.waiting_label()),
                            })?,
                        )
                        .cell(
                            "company",
                            Cell::text(self.company_label(item.request.company)),
                        )
                        .cell("requester", Cell::text(label(item.request.initiator)))
                        .cell("amount", Cell::text(item.amount_text().unwrap_or_default()))
                        .cell("stage", Cell::text(&stage.label))
                        .cell(
                            "cover",
                            Cell::text(item.covering_for.map(label).unwrap_or_default()),
                        );
                    for (key, time) in [
                        ("submitted", Some(item.submitted_at.as_str())),
                        ("due", item.due_at.as_deref()),
                    ] {
                        if let Some(time) = time {
                            if let Ok(at) = time.parse::<jiff::Timestamp>() {
                                let r = display.render(
                                    at,
                                    bilibi_datetime::Format::DateTime,
                                    bilibi_datetime::Precision::Minute,
                                );
                                row = row.cell(
                                    key,
                                    Cell::instant(Instant::new(
                                        &r.iso,
                                        &r.text,
                                        &r.company,
                                        &r.utc,
                                        r.mode.as_str(),
                                    )),
                                );
                            }
                        }
                    }
                    rows.push(row);
                }
                parts.push(self.table(rows, "Waiting for me")?);
                if self.next.is_some() {
                    parts.push(button("More requests", "more", "", "")?);
                }
                if let Some(pref) = &self.email_pref {
                    let default_label = if pref.workspace_default {
                        "Follow workspace default (On)"
                    } else if pref.every_notification {
                        "Follow my notification settings (On)"
                    } else {
                        "Follow workspace default (Off)"
                    };
                    let mut pref_field = select(
                        "email_mode",
                        "Approval notification emails",
                        &pref.mode,
                        choices(&[
                            (default_label, "default"),
                            ("Always email me", "on"),
                            ("Never email me", "off"),
                        ]),
                    );
                    if scope.impersonator().is_some() {
                        pref_field = pref_field
                            .hint(
                                "Personal email preferences cannot be changed while impersonating.",
                            )
                            .disabled();
                    }
                    parts.push(render(Card {
                        id: "approval-email-card",
                        title: "Email notifications",
                        class: "max-w-xl",
                        body: form(
                            "approval-email-preference",
                            "email_preference",
                            vec![pref_field],
                            Html::EMPTY,
                            true,
                        )?,
                        ..Card::default()
                    })?);
                }
            }
        }
        self.leaves_page = false;
        let dialog = if let Some(dialog) = &self.dialog {
            let code = dialog
                .code(
                    self.pages.engine.approval.step_up.as_deref(),
                    scope,
                    self.id.unwrap_or_default(),
                    &self.step_up_error,
                )
                .await?;
            self.leaves_page = code.leaves_page;
            dialog.render(&self.reason, &self.error, code, self.detail.as_ref())?
        } else {
            Html::EMPTY
        };
        View {
            variant: self.variant(),
            title: self.heading(),
            tabs,
            timezone_request: (self.mode == "cover" && !self.cases.is_empty())
                .then_some(self.timezone_request.as_str()),
            record: if self.mode == "detail" {
                self.id.map(|id| id.to_string())
            } else {
                None
            },
            parts,
            dialog,
            flash: match &self.flash {
                Some((StatusKind::Success, message)) => FlashMap {
                    success: message,
                    ..NO_FLASH
                },
                Some((_, message)) => FlashMap {
                    error: message,
                    ..NO_FLASH
                },
                None => NO_FLASH,
            },
        }
        .render()
        .map_err(|_| Error::Internal)
    }
    fn table(&self, rows: Vec<FlexRow>, caption: &str) -> Result<Html> {
        let rows_have_actions = rows.iter().any(|row| !row.actions.is_empty());
        let mut table = FlexTable::new("approval-rows", self.columns.flex_columns(), rows);
        table.caption = caption;
        table.actions = rows_have_actions;
        table.event = "grid";
        let mut table = match self.mode {
            "exceptions" => {
                table.phone_columns(&["record", "reviewed", "requester", "stage", "created"])
            }
            "cover" => table.phone_columns(&["request", "stage", "requester", "submitted", "due"]),
            _ => table.phone_columns(&["request", "requester", "amount", "stage", "due"]),
        };
        self.columns.apply_to(&mut table);
        let (title, detail) = match self.mode {
            "cover" if self.cases.is_empty() && !self.any_delegable_case => (
                "Cover is not available",
                "None of the active approval types allow temporary cover.",
            ),
            "cover" if self.cases.is_empty() => (
                "No cover arrangements",
                "You can arrange temporary cover once your account has approval permission for an approval type that allows cover.",
            ),
            "cover" => (
                "No cover arrangements",
                "Arrange temporary approval cover for this company.",
            ),
            "exceptions" => (
                "No approval exceptions",
                "Control overrides and permitted separation exceptions appear here.",
            ),
            _ => ("No requests waiting", ""),
        };
        table.empty = Some(TableEmpty::State(EmptyState::missing(title, detail)));
        render(table)
    }
    fn company_label(&self, id: i64) -> String {
        self.companies
            .iter()
            .find(|c| c.value == id.to_string())
            .map(|c| c.label.clone())
            .unwrap_or_else(|| format!("Company {id}"))
    }
    pub(super) fn company_field(&self) -> Field {
        let choices: Vec<Choice> = self
            .companies
            .iter()
            .filter(|choice| !choice.value.is_empty())
            .cloned()
            .collect();
        let several = choices.len() > 1;
        let value = self
            .work_company
            .map(|id| id.to_string())
            .unwrap_or_default();
        let field = select("company", "Company", &value, choices);
        if several {
            field.required()
        } else {
            field
        }
    }
    /// The company a rules or cover form writes: the submitted one only when it
    /// is reachable, otherwise the one reachable company. Never another one.
    fn chosen_work_company(&mut self, input: &HashMap<String, String>) -> Option<i64> {
        if let Some(company) = input
            .get("company")
            .and_then(|value| value.parse::<i64>().ok())
        {
            self.work_company = Some(company);
        }
        self.work_company.filter(|id| {
            self.companies
                .iter()
                .any(|choice| !choice.value.is_empty() && choice.value == id.to_string())
        })
    }
    pub(super) fn case_field(&self) -> Field {
        select(
            "case",
            "Approval type",
            &self.selected,
            self.cases
                .iter()
                .map(|c| Choice::from((c.label, c.key)))
                .collect(),
        )
    }
    fn open_dialog(&mut self, dialog: Dialog) {
        self.reason.clear();
        self.error.clear();
        self.step_up_error.clear();
        self.dialog = Some(dialog);
    }
    /// Opens the decision the address names, after its 2FA setup left the page.
    fn reopen_decision(&mut self, query: &HashMap<String, String>) {
        if self.mode != "detail" {
            return;
        }
        match Dialog::reopen(
            &self.pages.engine,
            self.detail.as_ref(),
            self.changed,
            query,
        ) {
            Ok(Some(dialog)) => self.open_dialog(dialog),
            Err(Error::Conflict) => {
                self.flash = Some((StatusKind::Error, bilibi_ui::stale_record().into()));
            }
            // Someone who may not decide sees the request without a dialog.
            Ok(None) | Err(_) => {}
        }
    }
    async fn event(&mut self, request: &mut LiveRequest<'_, Scope>, event: &Value) -> Result<()> {
        let kind = value(event, "type");
        let input = fields(event);
        if kind == "browser_timezone" && self.mode == "cover" && !self.cases.is_empty() {
            self.browser_zone = input
                .get("timezone")
                .filter(|zone| bilibi_datetime::valid_timezone(zone))
                .cloned();
            return Ok(());
        }
        if kind.starts_with("approval.") {
            let dialog = self.dialog.clone().ok_or(Error::Conflict)?;
            if kind != format!("approval.{}", dialog.contract) {
                return Err(Error::Forbidden);
            }
            if let Some(reason) = input.get("reason") {
                self.reason.clone_from(reason);
            }
            self.error.clear();
            self.step_up_error.clear();
            let required = dialog.reason_required(self.detail.as_ref());
            let reason = self.reason.trim();
            if required && reason.is_empty() {
                self.error = "Enter a reason.".into();
                return Ok(());
            }
            if reason.len() > dialog.case.reason_bytes
                || reason.chars().count() > dialog.case.reason_characters
            {
                self.error = format!(
                    "Shorten the reason to {} characters or fewer.",
                    dialog.case.reason_characters
                );
                return Ok(());
            }
            let mut input = dialog.input.clone();
            input["reason"] = json!(self.reason.trim());
            let post = StepUpCode::posted(event);
            let presented = match dialog.step_up {
                Some(_) => bilibi_step_up::present_inline(request.scope, post.code, post.method),
                None => request.scope.clone(),
            };
            let call = Call {
                scope: &presented,
                credential: request.credential,
                service: SERVICE,
                event: &kind,
                contract: dialog.contract,
            };
            match self.pages.contracts.submit(request.db, &call, input).await {
                Ok(_) => {
                    self.dialog = None;
                    self.policy = None;
                    let message = if dialog.contract == dialog.case.policy_contract {
                        if dialog.input["withdraw"] == true {
                            "Approval is off for new requests."
                        } else {
                            "Approval rules were published."
                        }
                    } else if dialog.contract == dialog.case.delegation_contract {
                        self.cover_draft = CoverDraft::default();
                        "Cover was arranged."
                    } else if dialog.contract == dialog.case.revoke_contract {
                        "Cover was ended."
                    } else if dialog.contract == dialog.case.recall_contract {
                        "The request was recalled."
                    } else if dialog.contract == dialog.case.review_contract {
                        "Your review was saved."
                    } else {
                        "Your decision was saved."
                    };
                    self.flash = Some((StatusKind::Success, message.into()));
                    self.load(request.db, request.scope).await?;
                }
                Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                    return Err(Error::Unauthorized)
                }
                Err(bilibi_agent_api::Error::Backend(e @ Error::StepUpRequired { .. }))
                    if dialog
                        .confirms_elsewhere(
                            self.pages.engine.approval.step_up.as_deref(),
                            request.scope,
                        )
                        .await? =>
                {
                    return Err(e)
                }
                Err(bilibi_agent_api::Error::Backend(Error::StepUpRequired { reason, .. })) => {
                    self.step_up_error =
                        bilibi_step_up::inline_refusal(reason, post.field_posted).into();
                }
                Err(error) => self.error = refusal(error, dialog.action()),
            }
            return Ok(());
        }
        match kind.as_str() {
            "filters" => {
                let posted = bilibi_ui::params::form_values_checked(
                    event,
                    bilibi_ui::list_state::FILTERS_FORM,
                    bilibi_ui::params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                self.list.apply_filters(&posted);
                self.list.filters.insert("cursor".into(), String::new());
                self.load(request.db, request.scope).await?;
            }
            "more" => {
                let cursor = if self.mode == "detail" {
                    self.history
                        .as_ref()
                        .and_then(|h| h.next_cursor)
                        .map(|v| v.to_string())
                } else if self.mode == "exceptions" {
                    self.exception_next.map(|v| v.to_string())
                } else {
                    self.next.map(encode_cursor)
                };
                if let Some(cursor) = cursor {
                    self.list.filters.insert("cursor".into(), cursor);
                    self.load(request.db, request.scope).await?;
                }
            }
            "grid" => {
                let _ = self.columns.handle(request.db, request.scope, &input).await;
            }
            "clear-flash" => self.flash = None,
            "email_preference" => {
                let mode = input
                    .get("email_mode")
                    .map(String::as_str)
                    .ok_or(Error::Invalid)?;
                let call = Call {
                    scope: request.scope,
                    credential: request.credential,
                    service: SERVICE,
                    event: "email_preference",
                    contract: crate::approval_email::SET_PREFERENCE,
                };
                match self
                    .pages
                    .contracts
                    .submit(request.db, &call, json!({"mode": mode}))
                    .await
                {
                    Ok(_) => {
                        self.flash = Some((
                            StatusKind::Success,
                            "Approval email preference saved.".into(),
                        ));
                        self.load(request.db, request.scope).await?;
                    }
                    Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized)
                    }
                    Err(_) => {
                        self.error = "Your approval email preference could not be saved.".into();
                    }
                }
            }
            "reason_change" => {
                self.reason = input.get("reason").cloned().unwrap_or_default();
            }
            "cancel_dialog" => {
                self.dialog = None;
                self.error.clear();
                self.step_up_error.clear();
            }
            "choose_case" => {
                if let Some(company) = input.get("company") {
                    self.list.filters.insert("company".into(), company.clone());
                }
                self.selected = input.get("case").cloned().unwrap_or_default();
                self.list
                    .filters
                    .insert("case".into(), self.selected.clone());
                self.policy = None;
                self.load(request.db, request.scope).await?;
            }
            "policy_draft" => {
                self.check_policy_access(request.db, request.scope).await?;
                self.apply_policy_draft(&input)?;
            }
            "move_stage" | "remove_stage" | "remove_seat" | "remove_rule" => {
                self.check_policy_access(request.db, request.scope).await?;
                if let Some(policy) = &mut self.policy {
                    if kind == "remove_seat" {
                        if let Some((stage, seat)) =
                            input.get("seat").and_then(|s| s.split_once(':'))
                        {
                            if let (Ok(stage), Ok(seat)) =
                                (stage.parse::<usize>(), seat.parse::<usize>())
                            {
                                if let Some(stage) = policy.stages.get_mut(stage) {
                                    if stage.seats.len() > 1 && seat < stage.seats.len() {
                                        stage.seats.remove(seat);
                                    }
                                }
                            }
                        }
                    } else if kind == "remove_rule" {
                        if let Some(i) = input.get("rule").and_then(|v| v.parse::<usize>().ok()) {
                            if i < policy.rules.len() {
                                policy.rules.remove(i);
                            }
                        }
                    } else if let Some(i) = input.get("stage").and_then(|v| v.parse::<usize>().ok())
                    {
                        if i < policy.stages.len() {
                            if kind == "move_stage" && i > 0 {
                                policy.stages.swap(i, i - 1);
                            } else if kind == "remove_stage" && policy.stages.len() > 1 {
                                policy.stages.remove(i);
                            }
                        }
                    }
                }
            }
            "add_rule" | "add_condition" | "add_rule_seat" => {
                self.check_policy_access(request.db, request.scope).await?;
                let case = self.selected_case()?;
                if let Some(policy) = &mut self.policy {
                    if kind == "add_rule" && policy.rules.len() < 64 {
                        let i = policy.rules.len();
                        policy.rules.push(ApprovalRule {
                            when: vec![crate::approval_policy_web::default_condition(case)?],
                            stages: vec![ApprovalStage {
                                key: format!("extra_{i}"),
                                label: format!("Extra review {}", i + 1),
                                mode: ApprovalMode::All,
                                seats: vec![crate::approval_policy_web::default_seat(case, 0)],
                            }],
                        });
                    } else if let Some(rule) = input
                        .get("rule")
                        .and_then(|v| v.parse::<usize>().ok())
                        .and_then(|r| policy.rules.get_mut(r))
                    {
                        if kind == "add_condition" && rule.when.len() < 16 {
                            rule.when
                                .push(crate::approval_policy_web::default_condition(case)?);
                        } else if let Some(stage) = rule.stages.first_mut() {
                            if stage.seats.len() < 32 {
                                stage.seats.push(crate::approval_policy_web::default_seat(
                                    case,
                                    stage.seats.len(),
                                ));
                            }
                        }
                    }
                }
            }
            "add_stage" | "add_seat" => {
                self.check_policy_access(request.db, request.scope).await?;
                let case = self.selected_case()?;
                if let Some(policy) = &mut self.policy {
                    if kind == "add_stage" && policy.stages.len() < 32 {
                        let i = policy.stages.len();
                        policy.stages.push(ApprovalStage {
                            key: format!("step_{i}"),
                            label: format!("Step {}", i + 1),
                            mode: ApprovalMode::All,
                            seats: vec![crate::approval_policy_web::default_seat(case, 0)],
                        });
                    } else if let Some(stage) = input
                        .get("stage")
                        .and_then(|v| v.parse::<usize>().ok())
                        .and_then(|i| policy.stages.get_mut(i))
                    {
                        if stage.seats.len() < 32 {
                            stage.seats.push(crate::approval_policy_web::default_seat(
                                case,
                                stage.seats.len(),
                            ));
                        }
                    }
                }
            }
            "policy_review" | "policy_withdraw" => {
                self.check_policy_access(request.db, request.scope).await?;
                let case = self.selected_case()?;
                let company = self.work_company.ok_or(Error::Invalid)?;
                let name = self
                    .companies
                    .iter()
                    .find(|choice| choice.value == company.to_string())
                    .ok_or(Error::Forbidden)?;
                let title = format!("{} · {}", case.label, name.label);
                if kind == "policy_withdraw" {
                    if !self.optional || self.policy_id <= 0 || self.policy.is_none() {
                        return Err(Error::Forbidden);
                    }
                    self.open_dialog(Dialog {
                        case,
                        contract: case.policy_contract,
                        input: json!({"company":company,"expected":self.policy_id,"withdraw":true}),
                        title,
                        detail: "Only new requests will skip approval.".into(),
                        verb: "Turn off approval".into(),
                        destructive: true,
                        reason_label: "Reason",
                        step_up: None,
                    });
                    return Ok(());
                }
                let policy = self.policy.as_ref().ok_or(Error::Invalid)?;
                match policy.validate(&case) {
                    Ok(()) => {
                        let input = json!({"company":company,"expected":self.policy_id,"policy":serde_json::to_string(policy).map_err(|_|Error::Invalid)?});
                        let explanation = self.policy_explanation(policy);
                        self.open_dialog(Dialog {
                            case,
                            contract: case.policy_contract,
                            input,
                            title,
                            detail: explanation,
                            verb: "Publish".into(),
                            destructive: false,
                            reason_label: "Reason",
                            step_up: None,
                        });
                    }
                    Err(_) => {
                        self.error =
                            crate::approval_policy_web::describe_policy_error(policy, &case);
                    }
                }
            }
            "decision" | "rejection" => {
                let item = self.detail.clone().ok_or(Error::Forbidden)?;
                let live = self
                    .pages
                    .engine
                    .approval_detail(request.db, request.scope, item.request.id)
                    .await?;
                if live.request.version != item.request.version
                    || live.subject_version != item.subject_version
                {
                    self.error = bilibi_ui::stale_record().into();
                    return Ok(());
                }
                let seat = input.get("seat").ok_or(Error::Invalid)?;
                let case = self.pages.engine.approval_case(&item.request.case)?;
                self.open_dialog(Dialog::decision(case, &item, seat, kind == "decision")?);
            }
            "recall" => {
                let history = self.history.as_ref().ok_or(Error::NotFound)?;
                let case = self.pages.engine.approval_case(&history.request.case)?;
                let input = json!({"request":history.request.id,"version":history.request.version});
                self.open_dialog(Dialog {
                    case,
                    contract: case.recall_contract,
                    input,
                    title: "Request recall".into(),
                    detail:
                        "This ends the waiting request. A corrected request needs fresh approval."
                            .into(),
                    verb: "Recall".into(),
                    destructive: true,
                    reason_label: "Reason",
                    step_up: None,
                });
            }
            "cover_end" => {
                let id = input
                    .get("delegation")
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let cover = self
                    .cover
                    .iter()
                    .find(|c| c["id"] == id)
                    .ok_or(Error::NotFound)?;
                let case = self.selected_case()?;
                let input = json!({"delegation":id,"version":cover["version"]});
                self.open_dialog(Dialog {
                    case,
                    contract: case.revoke_contract,
                    input,
                    title: "Cover cancellation".into(),
                    detail: "Future decisions will return to their usual approver.".into(),
                    verb: "End cover".into(),
                    destructive: true,
                    reason_label: "Reason",
                    step_up: None,
                });
            }
            "cover_review" => {
                self.cover_draft = CoverDraft {
                    delegate: input.get("delegate").cloned().unwrap_or_default(),
                    starts: input.get("starts").cloned().unwrap_or_default(),
                    ends: input.get("ends").cloned().unwrap_or_default(),
                };
                self.selected = input.get("case").cloned().unwrap_or_default();
                let case = self.selected_case()?;
                let Some(company) = self.chosen_work_company(&input) else {
                    self.error = "Choose a company.".into();
                    return Ok(());
                };
                let Some(delegate) =
                    bilibi_ui::params::positive_id(Some(&self.cover_draft.delegate))
                else {
                    self.error = "Choose a cover account.".into();
                    return Ok(());
                };
                let Some(zone) = self
                    .cover_zone
                    .as_deref()
                    .and_then(|name| jiff::tz::TimeZone::get(name).ok())
                else {
                    self.error = "Reload the page to get your time zone.".into();
                    return Ok(());
                };
                let starts_raw = self.cover_draft.starts.trim();
                if starts_raw.is_empty() {
                    self.error = "Enter a start date and time.".into();
                    return Ok(());
                }
                let ends_raw = self.cover_draft.ends.trim();
                if ends_raw.is_empty() {
                    self.error = "Enter an end date and time.".into();
                    return Ok(());
                }
                let parse_utc = |raw: &str| -> Option<jiff::Timestamp> {
                    let wall = raw.parse::<jiff::civil::DateTime>().ok()?;
                    match zone.to_ambiguous_timestamp(wall).offset() {
                        jiff::tz::AmbiguousOffset::Unambiguous { offset } => {
                            offset.to_timestamp(wall).ok()
                        }
                        _ => None,
                    }
                };
                let (Some(starts), Some(ends)) = (parse_utc(starts_raw), parse_utc(ends_raw))
                else {
                    self.error =
                        "Enter a valid start and end date and time in this time zone.".into();
                    return Ok(());
                };
                if ends <= starts {
                    self.error = "The end time must be after the start time.".into();
                    return Ok(());
                }
                let input = json!({
                    "company": company,
                    "delegate": delegate,
                    "starts": starts.to_string(),
                    "ends": ends.to_string(),
                });
                self.open_dialog(Dialog {
                    case,
                    contract: case.delegation_contract,
                    input,
                    title: "Approval cover".into(),
                    detail: "The cover account needs approval permission and can never approve requests it submitted.".into(),
                    verb: "Arrange cover".into(),
                    destructive: false,
                    reason_label: "Reason",
                    step_up: None,
                });
            }
            "exception_review" => {
                let id = input
                    .get("exception")
                    .and_then(|v| v.parse::<i64>().ok())
                    .ok_or(Error::Invalid)?;
                let item = self
                    .exceptions
                    .iter()
                    .find(|e| e.id == id)
                    .ok_or(Error::NotFound)?;
                if !item.reviewable {
                    return Err(Error::Forbidden);
                }
                let case = self.pages.engine.approval_case(&item.case)?;
                self.open_dialog(Dialog {
                    case,
                    contract: case.review_contract,
                    input: json!({"exception":id}),
                    title: "Exception review".into(),
                    detail: "Records your inspection without approving or repeating the action."
                        .into(),
                    verb: "Record review".into(),
                    destructive: false,
                    reason_label: "Review note",
                    step_up: None,
                });
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
    async fn check_policy_access(&self, db: &Db, scope: &Scope) -> Result<()> {
        let case = self.selected_case()?;
        let client = db.get().await?;
        bilibi_authz::authorize_key(&**client, scope, case.policy_capability).await
    }
}
fn approval_state(value: &str) -> &str {
    match value {
        "awaiting" => "Waiting",
        "approved" => "Approved",
        "rejected" => "Rejected",
        "recalled" => "Recalled",
        "superseded" => "Replaced",
        other => other,
    }
}
fn humanize_kind(kind: &str) -> String {
    let replaced = kind.replace('_', " ");
    let mut chars = replaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}
fn detail_rule_summary(stages: &[ApprovalStage]) -> String {
    if let [stage] = stages {
        if let [seat] = stage.seats.as_slice() {
            if seat.label.eq_ignore_ascii_case("approver") {
                return if stage.mode == ApprovalMode::All {
                    "Every approver must approve. One rejection ends the request.".into()
                } else {
                    "Any approver can approve. One rejection ends the request.".into()
                };
            }
            return format!(
                "{} must approve. One rejection ends the request.",
                seat.label
            );
        }
        let seats = stage
            .seats
            .iter()
            .map(|s| s.label.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return if stage.mode == ApprovalMode::All {
            format!("All of {seats} must approve. One rejection ends the request.")
        } else {
            format!("Any one of {seats} can approve. One rejection ends the request.")
        };
    }
    let steps = stages
        .iter()
        .map(|s| {
            if let [seat] = s.seats.as_slice() {
                if s.label.eq_ignore_ascii_case("approval")
                    || s.label.eq_ignore_ascii_case(&seat.label)
                {
                    return seat.label.clone();
                }
                return format!("{} ({})", s.label, seat.label);
            }
            let seats = s
                .seats
                .iter()
                .map(|seat| seat.label.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "{}: {} of {}",
                s.label,
                if s.mode == ApprovalMode::All {
                    "all"
                } else {
                    "any"
                },
                seats
            )
        })
        .collect::<Vec<_>>()
        .join(", then ");
    format!("Approval needs {steps}. One rejection ends the request.")
}
impl bilibi_ui::page::Page<Scope, Error> for Pages {
    fn keywords(&self, op: &str) -> &'static [&'static str] {
        match op {
            "inbox" => &["approve", "approval inbox"],
            _ => &[],
        }
    }
    fn title(&self, op: &str) -> Option<&'static str> {
        Some(match op {
            "rules" => "Approval rules",
            "cover" => "Approval cover",
            "exceptions" => "Approval exceptions",
            "detail" => "Approval request",
            _ => "Waiting for me",
        })
    }
    fn render<'a>(&'a self, req: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = req.scope.ok_or(Error::Unauthorized)?;
            let mut state = State::new(self, &req)?;
            state.load(req.db, scope).await?;
            state.reopen_decision(req.query);
            Ok(PageBody {
                html: state.body(req.db, scope).await?,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, req: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let scope = req.scope.ok_or(Error::Unauthorized)?;
            let mut state = State::new(self, &req)?;
            state.load(req.db, scope).await?;
            state.reopen_decision(req.query);
            Ok(Some(Box::new(state) as Box<dyn LiveState<Scope, Error>>))
        })
    }
}
impl LiveState<Scope, Error> for State {
    fn update<'a>(&'a mut self, mut req: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut notice = None;
            match req.input {
                LiveInput::Refresh => self.load(req.db, req.scope).await?,
                LiveInput::Params(params) => {
                    if self.mode == "rules" {
                        self.selected.clear();
                        self.policy = None;
                    }
                    self.list = ListState::parse(
                        params,
                        self.list
                            .spec()
                            .clone()
                            .shared()
                            .map_err(|_| Error::Internal)?,
                    )
                    .map_err(|_| Error::Invalid)?;
                    self.load(req.db, req.scope).await?;
                    self.dialog = None;
                    self.reopen_decision(params);
                }
                LiveInput::Event(event) => {
                    if let Err(error) = self.event(&mut req, event).await {
                        if matches!(error, Error::Unauthorized | Error::StepUpRequired { .. }) {
                            return Err(error);
                        }
                        let action = match self.mode {
                            "rules" => "change approval rules",
                            "cover" => "change approval cover",
                            "exceptions" => "review this exception",
                            "detail" if value(event, "type") == "recall" => "recall this request",
                            _ => "decide this request",
                        };
                        self.error = refusal(error.into(), action);
                    }
                    if !self.error.is_empty() {
                        notice = Some((StatusKind::Error, self.error.clone()));
                    }
                }
            }
            Ok(LiveBody {
                notice,
                html: self.body(req.db, req.scope).await?,
                query: match self.mode {
                    "detail" => self
                        .dialog
                        .as_ref()
                        .filter(|_| self.leaves_page)
                        .map(Dialog::address)
                        .unwrap_or_default(),
                    "rules" | "cover" => {
                        let mut params = HashMap::new();
                        for key in ["company", "case"] {
                            if let Some(value) = self.list.filters.get(key) {
                                if !value.is_empty() {
                                    params.insert(key.into(), value.clone());
                                }
                            }
                        }
                        params
                    }
                    _ => self.list.to_params(),
                },
                ..LiveBody::default()
            })
        })
    }
}
macro_rules! route{($id:literal,$path:literal,$op:literal,$scope:ident)=>{inventory::submit!{bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::ROUTES,$id,bilibi_module_registry::Provenance{module:"base/workflow",source:file!(),line:line!()},&bilibi_module_registry::contributions::Route { company_scope: bilibi_module_registry::contributions::CompanyScope::$scope,method:bilibi_module_registry::contributions::Method::Get,path:$path,service:SERVICE,operation:$op,access:bilibi_module_registry::contributions::Access::Capability(VIEW),framed:true})}};}
route!(
    "base/workflow.approvals",
    "/workflow/approvals",
    "inbox",
    Tenant
);
route!(
    "base/workflow.approval-detail",
    "/workflow/approvals/{id}",
    "detail",
    Tenant
);
route!(
    "base/workflow.approval-rules",
    "/workflow/approval-rules",
    "rules",
    Company
);
route!(
    "base/workflow.approval-cover",
    "/workflow/approval-cover",
    "cover",
    Company
);
route!(
    "base/workflow.approval-exceptions",
    "/workflow/approval-exceptions",
    "exceptions",
    Company
);
inventory::submit! {bilibi_module_registry::Contribution::new(bilibi_module_registry::contributions::PAGE_WRITES,SERVICE,bilibi_module_registry::Provenance{module:"base/workflow",source:file!(),line:line!()},&bilibi_module_registry::contributions::PageWrites{service:SERVICE,contracts:&[("email_preference",crate::approval_email::SET_PREFERENCE)],pending:bilibi_module_registry::contributions::Pending::None})}
inventory::submit! {bilibi_module_registry::Contribution::new(bilibi_agent_api::page::PAGE_FAMILIES,SERVICE,bilibi_module_registry::Provenance{module:"base/workflow",source:file!(),line:line!()},&bilibi_agent_api::page::PageFamily{service:SERVICE,event_prefix:"approval."})}
inventory::submit! {bilibi_module_registry::Contribution::new(bilibi_authz::VOCABULARY,"workflow.approval.view",bilibi_module_registry::Provenance{module:"base/workflow",source:file!(),line:line!()},&bilibi_authz::VocabularyContribution{domains:&[],verbs:&[],capabilities:&[bilibi_authz::CapabilityDefinition::tenant(VIEW)],roles:&[bilibi_authz::RoleDefinition{code:"tenant_owner",name:"Tenant Owner",description:"Contributed system role; reconciled explicitly",grant_all:false,capabilities:&[VIEW]},bilibi_authz::RoleDefinition::staff(&[VIEW])],system_principals:&[]})}
