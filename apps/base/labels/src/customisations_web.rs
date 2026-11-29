//! Read-only inventory of customisations contributed by their owners.
use crate::receipt_display::{preview_text, receipt_columns, receipt_value, receipt_where};
use crate::{
    CustomisationRow, CustomisationSection, PreviewLink, ReceiptCorrection, ReceiptSource,
    UndoAction, CUSTOMISATIONS,
};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Db, Error, Result};
use bilibi_principal_directory::{PrincipalKind, PrincipalRef};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::FILTERS_FORM,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    params, Alert, BuiltinColumn, Button, Card, Cell, Filter, FlashMap, FlexRow, FlexTable, Header,
    Html, IconButton, Instant, ListColumns, ListSpec, ListState, Pagination, SectionHeading,
    StatusKind, Tab, TableEmpty, Tabs, NO_FLASH,
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

const PAGE_SIZES: [u64; 3] = [25, 50, 100];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 50,
        page_size_param: "per_page".into(),
        ..ListSpec::default()
    }
    .shared()
    .expect("customisations list spec")
});

static RECEIPT_SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        param_prefix: "receipt_".into(),
        filters: [("before".into(), Filter::string(""))].into(),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("receipt list spec")
});

#[derive(Clone)]
pub(crate) struct Pages {
    pub db: Db,
    pub settings: Arc<bilibi_settings::Settings>,
    pub contracts: Arc<PageContracts>,
    pub sections: Vec<&'static CustomisationSection>,
    pub previews: HashMap<&'static str, &'static PreviewLink>,
    pub receipt_sources: Vec<&'static ReceiptSource>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
    pub directory: Arc<bilibi_principal_directory::PrincipalDirectory>,
}
#[derive(Clone)]
struct Item {
    section: &'static CustomisationSection,
    action: Option<&'static UndoAction>,
    row: CustomisationRow,
}
impl Item {
    fn key(&self) -> String {
        format!("{}:{}", self.row.audit_kind, self.row.audit_id)
    }

    fn action_key(&self) -> String {
        format!("{}@{}", self.key(), self.row.revision)
    }
}
#[derive(Template)]
#[template(
    source = r#"{% import "dialog.html" as dialog %}{% call dialog::confirm_dialog(id="customisations-confirm", consequence=title, detail=detail, body=banner, confirm=action.label, working="Working…", confirm_event=action.event, cancel_event="cancel_confirm", confirm_key=key) %}{% endcall %}"#,
    ext = "html"
)]
struct UndoDialog<'a> {
    title: String,
    action: &'a UndoAction,
    key: String,
    detail: String,
    banner: Html,
}
#[derive(Clone)]
struct ReceiptItem {
    key: String,
    correction: ReceiptCorrection,
}
#[derive(Template)]
#[template(
    source = r#"{% import "dialog.html" as dialog %}{% call dialog::confirm_dialog(id="receipt-confirm", consequence="Undo this change?", detail=detail, body=banner, confirm="Undo", working="Working…", confirm_event=item.correction.event, cancel_event="cancel_receipt", confirm_key=item.key) %}{% endcall %}"#,
    ext = "html"
)]
struct ReceiptDialog<'a> {
    item: &'a ReceiptItem,
    detail: &'a str,
    banner: Html,
}
/// The company page: one tab strip, one table at a time.
#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% import "feedback.html" as feedback %}<div data-shared-ui>{% call feedback::flash_group(messages=flash) %}{% endcall %}{% call ui::page(id="customisations-page") %}{{ header }}{{ tabs }}{{ restricted }}{{ body }}{{ dialog }}{% endcall %}</div>"#,
    ext = "html"
)]
struct View<'a> {
    flash: FlashMap<'a>,
    header: Html,
    tabs: Html,
    restricted: Html,
    body: Html,
    dialog: Html,
}
/// A person's own customisations, in the shared My settings layout.
#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% import "feedback.html" as feedback %}{% import "settings.html" as settings %}<div data-shared-ui>{% call feedback::flash_group(messages=flash) %}{% endcall %}{% call ui::page(id="customisations-page") %}{% call settings::layout(header=header, current=bilibi_ui::SettingsTab::Customisations, heading="Customisations", subheading="Undo a change to return it to the standard setting. Customisations are changes you made to the standard settings, such as your pins, landing page and dashboard.") %}{{ restricted }}{{ body }}{% endcall %}{{ dialog }}{% endcall %}</div>"#,
    ext = "html"
)]
struct PersonalView<'a> {
    flash: FlashMap<'a>,
    header: Html,
    restricted: Html,
    body: Html,
    dialog: Html,
}
/// Whose customisations a page lists: the company's, or the signed-in
/// person's own preferences (sections with `personal` set).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Company,
    Personal,
}
impl Mode {
    fn path(self) -> &'static str {
        match self {
            Mode::Company => "/admin/customisations",
            Mode::Personal => "/settings/customisations",
        }
    }
}
/// The company page's tabs, kept in the address as `tab`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Current,
    History,
}
impl Pane {
    const ALL: [(Pane, &'static str, &'static str); 2] = [
        (Pane::Current, "current", "Current"),
        (Pane::History, "history", "History"),
    ];
    fn parse(mode: Mode, query: &HashMap<String, String>) -> Self {
        match (mode, query.get("tab").map(String::as_str)) {
            (Mode::Company, Some("history")) => Pane::History,
            _ => Pane::Current,
        }
    }
    fn key(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(pane, ..)| *pane == self)
            .map_or("current", |(_, key, _)| key)
    }
}
/// The page operation each route names: the company page and the person's own.
fn mode_of(operation: &str) -> Option<Mode> {
    match operation {
        "index" => Some(Mode::Company),
        "personal" => Some(Mode::Personal),
        _ => None,
    }
}
fn render(t: impl Template) -> Result<Html> {
    Html::render(&t).map_err(|_| Error::Internal)
}
struct Index {
    pages: Pages,
    mode: Mode,
    pane: Pane,
    list: ListState,
    receipt_list: ListState,
    columns: ListColumns,
    receipt_columns: ListColumns,
    items: Vec<Item>,
    confirm: Option<(Item, String)>,
    receipt_confirm: Option<(ReceiptItem, String)>,
    flash: Option<(StatusKind, String)>,
    shown: usize,
}
impl Index {
    fn new(pages: Pages, mode: Mode, query: &HashMap<String, String>) -> Result<Self> {
        // A person's own changes are theirs: no "Changed by" column.
        let columns = match mode {
            Mode::Company => ListColumns::mount(
                "customisations",
                vec![
                    BuiltinColumn::new("section", "Kind"),
                    BuiltinColumn::new("change", "Customisation"),
                    BuiltinColumn::new("actor", "Changed by"),
                    BuiltinColumn::new("when", "Changed"),
                ],
            ),
            Mode::Personal => ListColumns::mount(
                "my-customisations",
                vec![
                    BuiltinColumn::new("section", "Kind"),
                    BuiltinColumn::new("change", "Customisation"),
                    BuiltinColumn::new("when", "Changed"),
                ],
            ),
        };
        Ok(Self {
            pages,
            mode,
            pane: Pane::parse(mode, query),
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            receipt_list: ListState::parse(query, RECEIPT_SPEC.clone())
                .map_err(|_| Error::Internal)?,
            columns: columns.map_err(|_| Error::Internal)?,
            receipt_columns: receipt_columns()?,
            items: vec![],
            confirm: None,
            receipt_confirm: None,
            flash: None,
            shown: 0,
        })
    }
    async fn event(&mut self, scope: &Scope, credential: &str, value: &Value) -> Result<()> {
        match value["type"].as_str().unwrap_or_default() {
            "filters" => self.list.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.list.put_page(value["page"].as_str()),
            "receipt_grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.receipt_columns.handle(&values);
            }
            "grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.columns.handle(&values);
            }
            "request_undo" => {
                let key = value["key"].as_str().ok_or(Error::Invalid)?;
                if let Some((item, action)) = self
                    .items
                    .iter()
                    .find(|item| item.action_key() == key)
                    .and_then(|item| Some((item.clone(), item.action?)))
                {
                    let call = Call {
                        scope,
                        credential,
                        service: CUSTOMISATIONS,
                        event: action.event,
                        contract: action.operation,
                    };
                    match self.pages.contracts.preview(&call, item.row.input.clone()).await {
                        Ok(reply) if reply["valid"] == true && reply["results"][0]["valid"] == true => {
                            let preview = &reply["results"][0]["preview"];
                            let facts = preview.get("result").unwrap_or(preview);
                            self.confirm = Some((item, preview_text(facts)));
                        }
                        Ok(reply) => {
                            let detail = reply["results"][0]["error"]["fields"].as_object().into_iter().flat_map(|fields| fields.values()).filter_map(Value::as_array).flatten().filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
                            let message = if detail.is_empty() { "The change cannot be reviewed. It may have changed or you may not have permission.".to_owned() } else { detail };
                            self.flash = Some((StatusKind::Error, message));
                        }
                        Err(ContractError::Backend(error @ (Error::Unauthorized | Error::StepUpRequired { .. }))) => return Err(error),
                        _ => self.flash = Some((StatusKind::Error, "The change cannot be reviewed. It may have changed or you may not have permission.".into())),
                    }
                }
            }
            "cancel_confirm" => self.confirm = None,
            "request_receipt_undo" => {
                let key = value["key"].as_str().ok_or(Error::Invalid)?;
                self.receipt_confirm = None;
                let reply = self.read_receipts(scope).await?;
                if let Some(item) = self.receipt_item(&reply, key) {
                    let call = Call {
                        scope,
                        credential,
                        service: CUSTOMISATIONS,
                        event: item.correction.event,
                        contract: item.correction.contract,
                    };
                    match self.pages.contracts.preview(&call, item.correction.input.clone()).await {
                        Ok(reply) if reply["valid"] == true && reply["results"][0]["valid"] == true => {
                            let preview = &reply["results"][0]["preview"];
                            let facts = preview.get("result").unwrap_or(preview);
                            self.receipt_confirm = Some((item, preview_text(facts)));
                        }
                        Ok(reply) => {
                            let fields = &reply["results"][0]["error"]["fields"]["key"];
                            let detail = fields.as_array().into_iter().flatten()
                                .filter_map(Value::as_str).collect::<Vec<_>>().join(" ");
                            if !detail.is_empty() {
                                self.flash = Some((StatusKind::Error, detail));
                            } else {
                                self.flash = Some((StatusKind::Error, "This change cannot be undone. It may have changed or you may not have permission.".into()));
                            }
                        }
                        Err(ContractError::Backend(error @ (Error::Unauthorized | Error::StepUpRequired { .. }))) => return Err(error),
                        _ => self.flash = Some((StatusKind::Error, "This change cannot be undone. It may have changed or you may not have permission.".into())),
                    }
                }
            }
            "cancel_receipt" => self.receipt_confirm = None,
            event if event.starts_with("customisation.receipt_") => {
                let Some((item, reviewed)) = self.receipt_confirm.take_if(|(item, _)| {
                    event == item.correction.event
                        && value["key"].as_str() == Some(item.key.as_str())
                }) else {
                    return Ok(());
                };
                let reply = self.read_receipts(scope).await?;
                if !self
                    .receipt_item(&reply, &item.key)
                    .is_some_and(|current| current.correction == item.correction)
                {
                    self.flash = Some((
                        StatusKind::Error,
                        "This change is no longer available to undo.".into(),
                    ));
                    return Ok(());
                }
                let call = Call {
                    scope,
                    credential,
                    service: CUSTOMISATIONS,
                    event: item.correction.event,
                    contract: item.correction.contract,
                };
                let preview = self
                    .pages
                    .contracts
                    .preview(&call, item.correction.input.clone())
                    .await;
                let same = match preview {
                    Ok(reply) if reply["valid"] == true && reply["results"][0]["valid"] == true => {
                        let preview = &reply["results"][0]["preview"];
                        preview_text(preview.get("result").unwrap_or(preview)) == reviewed
                    }
                    Err(ContractError::Backend(
                        error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                    )) => return Err(error),
                    _ => false,
                };
                if !same {
                    self.flash = Some((
                        StatusKind::Error,
                        "The result changed. Review again before undoing.".into(),
                    ));
                    return Ok(());
                }
                match self
                    .pages
                    .contracts
                    .commit(&call, item.correction.input)
                    .await
                {
                    Ok(_) => {
                        self.flash = Some((StatusKind::Success, "The change was undone.".into()))
                    }
                    Err(ContractError::Backend(
                        error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                    )) => return Err(error),
                    _ => self.flash = Some((
                        StatusKind::Error,
                        "The change could not be undone. Review the current version and try again."
                            .into(),
                    )),
                }
            }
            event if event.starts_with("customisation.") => {
                let Some((item, _)) = self.confirm.take_if(|(item, _)| {
                    item.action.is_some_and(|action| event == action.event)
                        && value["key"].as_str() == Some(item.action_key().as_str())
                }) else {
                    return Ok(());
                };
                let action = item.action.ok_or(Error::Internal)?;
                let call = Call {
                    scope,
                    credential,
                    service: CUSTOMISATIONS,
                    event: action.event,
                    contract: action.operation,
                };
                let message = match self.pages.contracts.commit(&call, item.row.input).await {
                    Ok(_) => {
                        self.flash =
                            Some((StatusKind::Success, "The customisation was changed.".into()));
                        return Ok(());
                    }
                    Err(ContractError::PlanRejected(_)) => {
                        "The customisation changed. Review again before trying.".into()
                    }
                    Err(ContractError::InvalidInput(fields)) => fields
                        .into_values()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(". "),
                    Err(ContractError::Backend(Error::Refused(message))) => message,
                    Err(ContractError::Backend(Error::Conflict)) => {
                        "The customisation changed. Review the updated row before trying again."
                            .into()
                    }
                    Err(ContractError::NotFound | ContractError::Backend(Error::NotFound)) => {
                        "The customisation is no longer available.".into()
                    }
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        "You do not have permission to make this change.".into()
                    }
                    Err(ContractError::Backend(error)) => return Err(error),
                    Err(_) => return Err(Error::Internal),
                };
                self.flash = Some((StatusKind::Error, message));
            }
            "clear-flash" => self.flash = None,
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
    async fn read_receipts(&self, scope: &Scope) -> Result<Value> {
        let mut input = serde_json::json!({"limit": self.receipt_list.page_size});
        if let Some(before) = self
            .receipt_list
            .filters
            .get("before")
            .and_then(|before| before.parse::<i64>().ok())
            .filter(|before| *before > 0)
        {
            input["before"] = serde_json::json!(before);
        }
        match self
            .pages
            .contracts
            .read(scope, "base.labels.receipts", &input)
            .await
        {
            Ok(reply) => Ok(reply["result"].clone()),
            Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                Ok(Value::Null)
            }
            Err(ContractError::Backend(error)) => Err(error),
            Err(_) => Err(Error::Internal),
        }
    }

    fn receipt_correction(&self, change: &Value) -> Option<ReceiptCorrection> {
        if change["can_undo"] != true {
            return None;
        }
        let source = self
            .pages
            .receipt_sources
            .iter()
            .find(|source| Some(source.kind) == change["kind"].as_str())?;
        (source.undo.as_ref()?.correction)(change, &change["effective"])
    }

    fn receipt_item(&self, reply: &Value, key: &str) -> Option<ReceiptItem> {
        let id = key.parse::<i64>().ok()?;
        let change = reply["receipts"]
            .as_array()?
            .iter()
            .flat_map(|group| group["changes"].as_array().into_iter().flatten())
            .find(|change| change["mutation_id"].as_i64() == Some(id))?;
        Some(ReceiptItem {
            key: key.into(),
            correction: self.receipt_correction(change)?,
        })
    }

    fn receipts(
        &mut self,
        reply: &Value,
        display: &bilibi_datetime::DisplayContext,
    ) -> Result<Html> {
        if let Some((item, _)) = &self.receipt_confirm {
            if !self
                .receipt_item(reply, &item.key)
                .is_some_and(|current| current.correction == item.correction)
            {
                self.receipt_confirm = None;
            }
        }
        if reply.is_null() {
            return render(Alert {
                id: "receipt-restricted",
                kind: StatusKind::Info,
                body: Html::text("You do not have access to the history of these changes."),
                ..Alert::default()
            });
        }
        let mut rows = Vec::new();
        for group in reply["receipts"].as_array().into_iter().flatten() {
            for change in group["changes"].as_array().into_iter().flatten() {
                let key = change["mutation_id"].to_string();
                let show = |key: &str| {
                    receipt_value(change["kind"].as_str().unwrap_or_default(), &change[key])
                };
                let when = change["when"]
                    .as_str()
                    .and_then(|when| when.parse().ok())
                    .map(|when| {
                        display.render(
                            when,
                            bilibi_datetime::Format::DateTime,
                            bilibi_datetime::Precision::Minute,
                        )
                    });
                let mut row = FlexRow::new(&key)
                    .slot(
                        "trace",
                        Html::text(group["trace"].as_str().unwrap_or_default()),
                    )
                    .slot(
                        "who",
                        Html::text(change["who"].as_str().unwrap_or("Unavailable")),
                    )
                    .slot("where", Html::text(&receipt_where(change)))
                    .slot("before", Html::text(&show("before")))
                    .slot("after", Html::text(&show("after")))
                    .slot("effective", Html::text(&show("effective")))
                    .slot(
                        "state",
                        Html::text(match change["changed_since"].as_bool() {
                            Some(true) => "Changed since",
                            Some(false) => "Current",
                            None => "—",
                        }),
                    );
                if let Some(when) = when {
                    row = row.cell(
                        "when",
                        Cell::instant(Instant::new(
                            &when.iso,
                            &when.text,
                            &when.company,
                            &when.utc,
                            when.mode.as_str(),
                        )),
                    );
                }
                if change["can_undo"] == true {
                    row.actions = render(IconButton {
                        event: "request_receipt_undo",
                        name: "key",
                        value: &key,
                        ..IconButton::new("unarchive", "Undo change")
                    })?;
                }
                rows.push(row);
            }
        }
        let mut table = FlexTable::new("receipt-table", self.receipt_columns.flex_columns(), rows);
        table.caption = "Changes to company customisations";
        table.actions = true;
        table.event = "receipt_grid";
        table.zoom = self.receipt_columns.zoom;
        table.suggestions = self.receipt_columns.flex_suggestions();
        table.add_query = &self.receipt_columns.add_query;
        table.framed = false;
        table.empty = Some(TableEmpty::Content(Html::text(
            "No changes to show on this page.",
        )));
        let mut body = render(table)?;
        let mut query = self.query();
        if query.remove("receipt_before").is_some() {
            body.push(&render(Button {
                href: &params::address(self.mode.path(), &query),
                body: Html::text("Latest changes"),
                ..Button::default()
            })?);
        }
        if let Some(before) = reply["next_before"].as_i64() {
            query.insert("receipt_before".into(), before.to_string());
            body.push(&render(Button {
                href: &params::address(self.mode.path(), &query),
                body: Html::text("Older changes"),
                ..Button::default()
            })?);
        }
        let mut history = render(SectionHeading {
            title: "Change history",
            description: "Every change to these settings, from the audit log: who made it, when, and the values before and after.",
            ..SectionHeading::default()
        })?;
        history.push(&render(Card {
            id: "receipt-card",
            inner_class: "p-0",
            body,
            ..Card::default()
        })?);
        Ok(history)
    }
    /// The tab's address: the current list, history cursor and tab.
    fn query(&self) -> HashMap<String, String> {
        let mut query = self.list.to_params();
        query.extend(self.receipt_list.to_params());
        if self.mode == Mode::Company {
            query.insert("tab".into(), self.pane.key().into());
        }
        query
    }
    /// The rows of the Current tab (or of a person's own page), and the
    /// sections this person may not read.
    async fn current(&mut self, scope: &Scope) -> Result<(Html, Vec<&'static str>)> {
        let mut items = Vec::new();
        let mut reads = HashMap::new();
        let mut restricted = Vec::new();
        for section in &self.pages.sections {
            let Some(undo) = &section.undo else {
                continue;
            };
            if section.personal != (self.mode == Mode::Personal) {
                continue;
            }
            let key = (undo.read, (undo.read_input)());
            let value = match reads.entry(key) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let (read, input) = entry.key();
                    let value = match self.pages.contracts.read(scope, read, input).await {
                        Ok(value) => Some(value),
                        Err(
                            ContractError::Forbidden | ContractError::Backend(Error::Forbidden),
                        ) => None,
                        Err(ContractError::Backend(error)) => return Err(error),
                        Err(_) => return Err(Error::Internal),
                    };
                    entry.insert(value)
                }
            };
            let Some(value) = value else {
                restricted.push(section.title);
                if self
                    .confirm
                    .as_ref()
                    .is_some_and(|(item, _)| std::ptr::eq(item.section, *section))
                {
                    self.confirm = None;
                }
                continue;
            };
            items.extend((undo.rows)(&value["result"]).into_iter().map(|row| Item {
                section,
                action: undo.action.as_ref(),
                row,
            }));
        }
        self.items = items;
        let client = self.pages.db.get().await?;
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
        let page = self.list.paginate(&self.items);
        let counts = page.counts;
        self.shown = page.entries.len();
        let refs: Vec<_> = page
            .entries
            .iter()
            .filter(|item| item.row.revision > 0)
            .map(|item| (item.row.audit_kind, item.row.audit_id, item.row.revision))
            .collect();
        let changes = bilibi_audit::latest_changes(&**client, scope, &refs).await?;
        let can_see_actor = self.mode == Mode::Company
            && bilibi_authz::effective_capabilities(&**client, scope)
                .await?
                .contains("admin.audit.log.list");
        let principal = |change: &bilibi_audit::LatestChange| {
            let kind = match change.actor_type.as_str() {
                "user" => PrincipalKind::User,
                "agent" => PrincipalKind::Agent,
                _ => return None,
            };
            PrincipalRef::new(kind, change.actor_id).ok()
        };
        let names = if can_see_actor {
            let candidates: Vec<_> = changes.iter().filter_map(principal).collect();
            Some(
                self.pages
                    .directory
                    .rank(&**client, scope, &candidates, &Default::default())
                    .await
                    .map_err(|_| Error::Internal)?,
            )
        } else {
            None
        };
        let mut rows = Vec::new();
        for item in page.entries {
            let change = changes.iter().find(|change| {
                change.kind == item.row.audit_kind
                    && change.id == item.row.audit_id
                    && change.revision == item.row.revision
            });
            let actor = match (names.as_ref(), change) {
                (_, None) if item.row.revision == 0 => "—".into(),
                (Some(names), Some(change)) => {
                    let mut label =
                        principal(change)
                            .map(|p| names.label(p))
                            .unwrap_or_else(|| {
                                change
                                    .system_principal
                                    .clone()
                                    .unwrap_or_else(|| change.actor_type.clone())
                            });
                    if let Some(id) = change.impersonator_id {
                        label.push_str(&format!(" · impersonated by User #{id}"));
                    }
                    label
                }
                (None, _) => "Restricted".into(),
                (Some(_), None) => "Unavailable".into(),
            };
            let when = if let Some(change) = change {
                let timestamp =
                    jiff::Timestamp::try_from(change.occurred_at).map_err(|_| Error::Internal)?;
                let value = display.render(
                    timestamp,
                    bilibi_datetime::Format::DateTime,
                    bilibi_datetime::Precision::Minute,
                );
                Cell::instant(Instant::new(
                    &value.iso,
                    &value.text,
                    &value.company,
                    &value.utc,
                    value.mode.as_str(),
                ))
            } else if item.row.revision == 0 {
                Cell::text("—")
            } else {
                Cell::text("Unavailable")
            };
            let change = if let Some((title, details)) = item.row.description.split_once('\n') {
                let id = format!("customisation-{}", item.key());
                let body = render(bilibi_ui::inline::InlineLongText {
                    field: bilibi_ui::inline::InlineField::new(
                        format!("{id}-text"),
                        "change",
                        "Change",
                        details,
                    )
                    .readonly(),
                    rows: 4,
                })?;
                let mut change = Html::text(title);
                change.push(&render(bilibi_ui::Fold {
                    id: &id,
                    title: "View wording and preview",
                    body,
                    ..Default::default()
                })?);
                change
            } else {
                Html::text(&item.row.description)
            };
            let mut row = FlexRow::new(item.key())
                .slot("section", Html::text(item.section.title))
                .slot("change", change)
                .cell("when", when);
            if self.mode == Mode::Company {
                row = row.slot("actor", Html::text(&actor));
            }
            if let Some(link) = item
                .section
                .undo
                .as_ref()
                .and_then(|undo| self.pages.previews.get(undo.read))
            {
                if let Some(path) = (link.path)(&item.row).filter(|path| {
                    path.starts_with('/')
                        && !path.starts_with("//")
                        && !path.contains('\\')
                        && !path.chars().any(char::is_control)
                }) {
                    row.actions.push(&render(IconButton {
                        href: &path,
                        ..IconButton::new("eye", link.label)
                    })?);
                }
            }
            if let Some(action) = item.action {
                row.actions.push(&render(IconButton {
                    event: "request_undo",
                    name: "key",
                    value: &item.action_key(),
                    ..IconButton::new("unarchive", action.label)
                })?);
            }
            rows.push(row);
        }
        let mut table = FlexTable::new("customisations-table", self.columns.flex_columns(), rows);
        table.zoom = self.columns.zoom;
        table.suggestions = self.columns.flex_suggestions();
        table.add_query = &self.columns.add_query;
        table.caption = match self.mode {
            Mode::Company => "Company customisations",
            Mode::Personal => "My customisations",
        };
        table.actions = true;
        table.framed = false;
        if counts.total_entries == 0 {
            table.empty = Some(TableEmpty::Content(Html::text(
                match (self.mode, restricted.is_empty()) {
                    (_, false) => "No customisations to show.",
                    (Mode::Company, true) => {
                        "No customisations yet. Ask your AI assistant to make a change."
                    }
                    (Mode::Personal, true) => {
                        "No customisations yet. Pin a page or change your dashboard to see it here."
                    }
                },
            )));
        }
        let mut body = render(table)?;
        body.push(&render(Pagination::new(
            "customisations-pagination",
            counts,
            &PAGE_SIZES,
        ))?);
        let mut card = Html::EMPTY;
        if self.mode == Mode::Company {
            card.push(&render(SectionHeading {
                title: "Current customisations",
                description: "Customisations are changes your company made to the standard settings, such as custom fields, workspaces, menu orders, brand and templates.",
                ..SectionHeading::default()
            })?);
        }
        card.push(&render(Card {
            id: "customisations-card",
            inner_class: "p-0",
            body,
            ..Card::default()
        })?);
        Ok((card, restricted))
    }
    /// The History tab: every change to the company's customisations.
    async fn history(&mut self, scope: &Scope) -> Result<Html> {
        let reply = self.read_receipts(scope).await?;
        let client = self.pages.db.get().await?;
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
        self.receipts(&reply, &display)
    }
    async fn render(&mut self, scope: &Scope) -> Result<String> {
        let (body, restricted) = match self.pane {
            Pane::Current => self.current(scope).await?,
            Pane::History => {
                self.shown = 0;
                (self.history(scope).await?, Vec::new())
            }
        };
        let client = self.pages.db.get().await?;
        let banner = if self.receipt_confirm.is_some() || self.confirm.is_some() {
            bilibi_system::Instance::resolve(&self.pages.settings, &**client)
                .await?
                .banner("customisation-review-instance", "mb-3")
                .map_err(|_| Error::Internal)?
        } else {
            Html::EMPTY
        };
        let dialog = if let Some((item, preview)) = &self.receipt_confirm {
            render(ReceiptDialog {
                item,
                detail: preview,
                banner,
            })?
        } else if let Some((item, preview)) = &self.confirm {
            let action = item.action.ok_or(Error::Internal)?;
            render(UndoDialog {
                title: format!(
                    "{}: {}?",
                    action.label,
                    item.row.description.lines().next().unwrap_or_default()
                ),
                action,
                key: item.action_key(),
                detail: format!("{} {}", action.detail, preview),
                banner,
            })?
        } else {
            Html::EMPTY
        };
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        let restricted = if restricted.is_empty() {
            Html::EMPTY
        } else {
            render(Alert {
                id: "customisations-restricted",
                kind: StatusKind::Warning,
                body: Html::text(&format!(
                    "You do not have access to these sections: {}.",
                    restricted.join(", ")
                )),
                ..Alert::default()
            })?
        };
        match self.mode {
            Mode::Company => {
                let mut query = HashMap::new();
                let tabs: Vec<_> = Pane::ALL
                    .iter()
                    .map(|(pane, key, label)| {
                        query.insert("tab".to_owned(), (*key).to_owned());
                        (
                            format!("customisations-tab-{key}"),
                            params::address(self.mode.path(), &query),
                            *label,
                            *pane == self.pane,
                        )
                    })
                    .collect();
                View {
                    flash,
                    restricted,
                    header: render(Header {
                        title: Html::text("Company customisations"),
                        subtitle: DESCRIPTION,
                        ..Header::default()
                    })?,
                    tabs: render(Tabs {
                        id: "customisations-tabs",
                        label: "Company customisations",
                        class: "mb-4",
                        tabs: tabs
                            .iter()
                            .map(|(id, href, label, current)| Tab {
                                id,
                                ..Tab::patch(href, label, *current)
                            })
                            .collect(),
                    })?,
                    body,
                    dialog,
                }
                .render()
            }
            Mode::Personal => PersonalView {
                flash,
                restricted,
                header: render(Header {
                    title: Html::text("My settings"),
                    ..Header::default()
                })?,
                body,
                dialog,
            }
            .render(),
        }
        .map_err(|_| Error::Internal)
    }
}
impl LiveState<Scope, Error> for Index {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.list =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?;
                    self.receipt_list = ListState::parse(values, RECEIPT_SPEC.clone())
                        .map_err(|_| Error::Internal)?;
                    let pane = Pane::parse(self.mode, values);
                    if pane != self.pane {
                        // A dialog belongs to the tab that opened it.
                        self.confirm = None;
                        self.receipt_confirm = None;
                        self.pane = pane;
                    }
                }
                LiveInput::Event(value) => {
                    self.event(request.scope, request.credential, value).await?
                }
            };
            let html = self.render(request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.query(),
                rows: self.shown,
                ..LiveBody::default()
            })
        })
    }
}
/// The line under the page title, shared with `Page::description` so page search matches it.
const DESCRIPTION: &str = "Undo a change to return it to the standard setting.";
impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some(DESCRIPTION)
    }
    fn title(&self, op: &str) -> Option<&'static str> {
        match op {
            "index" => Some("Company customisations"),
            "personal" => Some("Customisations"),
            _ => None,
        }
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let mode = mode_of(request.operation).ok_or(Error::NotFound)?;
            let html = Index::new(self.clone(), mode, request.query)?
                .render(request.scope.ok_or(Error::Unauthorized)?)
                .await?;
            Ok(PageBody {
                html,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            Ok(match mode_of(request.operation) {
                Some(mode) => Some(Box::new(Index::new(self.clone(), mode, request.query)?)
                    as Box<dyn LiveState<Scope, Error>>),
                None => None,
            })
        })
    }
}
