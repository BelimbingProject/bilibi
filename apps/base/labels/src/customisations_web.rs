//! The Company customisations page and My settings › Customisations: the rows
//! their owners contribute, each with its owner's undo action.
use crate::{CustomisationRow, CustomisationSection, PreviewLink, UndoAction, CUSTOMISATIONS};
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
        PageFuture, PageRequest, PanelSpec,
    },
    params, ActionLink, Alert, BuiltinColumn, Card, Cell, FlashMap, FlexRow, FlexTable, Header,
    Html, IconButton, Instant, ListColumns, ListSpec, ListState, LivePanelAnchor, Pagination,
    StatusKind, TableEmpty, NO_FLASH,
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

#[derive(Clone)]
pub(crate) struct Pages {
    pub contracts: Arc<PageContracts>,
    pub sections: Vec<&'static CustomisationSection>,
    pub previews: HashMap<&'static str, &'static PreviewLink>,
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
    source = r#"{% import "dialog.html" as dialog %}{% call dialog::confirm_dialog(id="customisations-confirm", consequence=title, detail=detail, confirm=action.label, working="Working…", confirm_event=action.event, cancel_event="cancel_confirm", confirm_key=key) %}{% endcall %}"#,
    ext = "html"
)]
struct UndoDialog<'a> {
    title: String,
    action: &'a UndoAction,
    key: String,
    detail: String,
}
/// The company page.
#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% import "feedback.html" as feedback %}<div data-shared-ui>{% call feedback::flash_group(messages=flash) %}{% endcall %}{% call ui::page(id="customisations-page") %}{{ header }}{{ restricted }}{{ body }}{{ dialog }}{% endcall %}</div>"#,
    ext = "html"
)]
struct View<'a> {
    flash: FlashMap<'a>,
    header: Html,
    restricted: Html,
    body: Html,
    dialog: Html,
}
/// A person's own customisations, in the shared My settings layout.
#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% import "feedback.html" as feedback %}{% import "settings.html" as settings %}<div data-shared-ui>{% call feedback::flash_group(messages=flash) %}{% endcall %}{% call ui::page(id="customisations-page") %}{% call settings::layout(header=header, current=bilibi_ui::SettingsTab::Customisations, show_ownership=show_ownership, heading="Customisations", subheading="Customisations are changes you made to the standard settings.") %}{{ restricted }}{{ body }}{% endcall %}{{ dialog }}{% endcall %}</div>"#,
    ext = "html"
)]
struct PersonalView<'a> {
    flash: FlashMap<'a>,
    header: Html,
    show_ownership: bool,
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
    list: ListState,
    columns: ListColumns,
    /// The reader may list audit logs, so the page offers its History control.
    history: bool,
    items: Vec<Item>,
    confirm: Option<(Item, String)>,
    flash: Option<(StatusKind, String)>,
    reload_shell: bool,
    shown: usize,
}
impl Index {
    fn new(pages: Pages, mode: Mode, query: &HashMap<String, String>) -> Result<Self> {
        // A person's own changes are theirs: no "Changed by" column.
        let columns = match mode {
            // no table: each row is another module's own customisation, from its own table
            Mode::Company => ListColumns::mount(
                "customisations",
                vec![
                    BuiltinColumn::new("section", "Kind"),
                    BuiltinColumn::new("change", "Customisation"),
                    BuiltinColumn::new("actor", "Changed by"),
                    BuiltinColumn::new("when", "Changed"),
                ],
            ),
            // no table: as the company list above
            Mode::Personal => ListColumns::mount(
                "my-customisations",
                vec![
                    BuiltinColumn::new("section", "Kind"),
                    BuiltinColumn::new("change", "Customisation"),
                    BuiltinColumn::new("when", "Changed"),
                ],
            ),
        };
        let mut columns = columns.map_err(|_| Error::Internal)?;
        columns.from_params(query);
        Ok(Self {
            pages,
            mode,
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns,
            history: false,
            items: vec![],
            confirm: None,
            flash: None,
            reload_shell: false,
            shown: 0,
        })
    }
    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        match value["type"].as_str().unwrap_or_default() {
            "filters" => self.list.apply_filters(
                &params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?,
            ),
            "page" => self.list.put_page(value["page"].as_str()),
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
                    match self
                        .pages
                        .contracts
                        .preview(db, &call, item.row.input.clone())
                        .await
                    {
                        Ok(reply)
                            if reply["valid"] == true && reply["results"][0]["valid"] == true =>
                        {
                            // Only the owner's plain-language summary: the preview's
                            // other facts are for agents, not for people.
                            let preview = &reply["results"][0]["preview"];
                            let facts = preview.get("result").unwrap_or(preview);
                            let summary = facts["summary"].as_str().unwrap_or_default();
                            self.confirm = Some((item, summary.trim().to_owned()));
                        }
                        Ok(reply) => {
                            let detail = reply["results"][0]["error"]["fields"]
                                .as_object()
                                .into_iter()
                                .flat_map(|fields| fields.values())
                                .filter_map(Value::as_array)
                                .flatten()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join(" ");
                            let message = if detail.is_empty() {
                                bilibi_ui::stale_record().to_owned()
                            } else {
                                detail
                            };
                            self.flash = Some((StatusKind::Error, message));
                        }
                        Err(ContractError::Backend(
                            error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
                        )) => return Err(error),
                        Err(
                            ContractError::Forbidden | ContractError::Backend(Error::Forbidden),
                        ) => {
                            self.flash =
                                Some((StatusKind::Error, bilibi_ui::forbidden("make this change")));
                        }
                        _ => {
                            self.flash = Some((StatusKind::Error, bilibi_ui::stale_record().into()))
                        }
                    }
                }
            }
            "cancel_confirm" => self.confirm = None,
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
                let message = match self.pages.contracts.commit(db, &call, item.row.input).await {
                    Ok(_) => {
                        self.flash =
                            Some((StatusKind::Success, "The customisation was changed.".into()));
                        if event == "customisation.branding" {
                            self.reload_shell = true;
                        }
                        return Ok(());
                    }
                    Err(ContractError::PlanRejected(_)) => bilibi_ui::stale_record().into(),
                    Err(ContractError::InvalidInput(fields)) => fields
                        .into_values()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(". "),
                    Err(ContractError::Backend(Error::Refused(message))) => message,
                    Err(ContractError::Backend(Error::Conflict | Error::Stale { .. })) => {
                        bilibi_ui::stale_record().into()
                    }
                    Err(ContractError::NotFound | ContractError::Backend(Error::NotFound)) => {
                        "The customisation is no longer available.".into()
                    }
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        bilibi_ui::forbidden("make this change")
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
    /// The rows of the page, and the
    /// sections this person may not read.
    async fn current(&mut self, db: &mut Db, scope: &Scope) -> Result<(Html, Vec<&'static str>)> {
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
                    let value = match self.pages.contracts.read(db, scope, read, input).await {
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
        self.history = can_see_actor;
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
                    ..IconButton::delete(action.label)
                })?);
            }
            rows.push(row);
        }
        let mut table =
            FlexTable::new("customisations-table", self.columns.flex_columns(), rows).pagination(
                Pagination::new("customisations-pagination", counts, &PAGE_SIZES),
            );
        self.columns.apply_to(&mut table);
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
        let body = render(table)?;
        // Everyone who can open the page, even with no rows, learns how to make a change.
        let mut ai_body = Html::text("To make a change, connect your AI bot in ");
        ai_body.push(&render(ActionLink {
            id: "customisations-ai-connections",
            href: "/settings/ai-connections",
            title: "Open AI Connect in My settings",
            body: Html::text("AI Connect"),
            ..ActionLink::default()
        })?);
        ai_body.push(&Html::text(" and ask it."));
        let mut card = render(Alert {
            id: "customisations-ai-note",
            kind: StatusKind::Info,
            class: "mb-2",
            body: ai_body,
        })?;
        card.push(&render(Card {
            id: "customisations-card",
            inner_class: "p-0",
            body,
            ..Card::default()
        })?);
        Ok((card, restricted))
    }
    async fn render(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        let (body, restricted) = self.current(db, scope).await?;
        let dialog = if let Some((item, preview)) = &self.confirm {
            let action = item.action.ok_or(Error::Internal)?;
            render(UndoDialog {
                title: format!(
                    "{}: {}?",
                    action.label,
                    item.row.description.lines().next().unwrap_or_default()
                ),
                action,
                key: item.action_key(),
                detail: if preview.is_empty() {
                    action.detail.to_owned()
                } else {
                    format!("{} {preview}", action.detail)
                },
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
                View {
                    flash,
                    restricted,
                    header: render(Header {
                        title: Html::text("Company customisations"),
                        subtitle: DESCRIPTION,
                        // The standard History control, scoped to customisation changes (see `panels`).
                        actions: if self.history {
                            render(LivePanelAnchor { id: HISTORY_PANEL })?
                        } else {
                            Html::EMPTY
                        },
                        ..Header::default()
                    })?,
                    body,
                    dialog,
                }
                .render()
            }
            Mode::Personal => {
                let show_ownership = {
                    let client = db.get().await?;
                    bilibi_tenancy::ownership_visible(&**client, scope).await?
                };
                PersonalView {
                    flash,
                    restricted,
                    header: render(Header {
                        title: Html::text("My settings"),
                        ..Header::default()
                    })?,
                    show_ownership,
                    body,
                    dialog,
                }
                .render()
            }
        }
        .map_err(|_| Error::Internal)
    }
}
/// The element the standard History control mounts into.
const HISTORY_PANEL: &str = "customisations-history";
impl LiveState<Scope, Error> for Index {
    fn panels(&self) -> Vec<PanelSpec> {
        if !self.history {
            return Vec::new();
        }
        // The record-history embed with no record: the latest changes to every
        // kind of customisation the company page lists, each headed by its
        // section's title and the record it names.
        let company = || {
            self.pages
                .sections
                .iter()
                .filter(|section| !section.personal)
        };
        let mut kinds: Vec<&str> = company()
            .flat_map(|section| section.audit_kinds)
            .map(|audit| audit.kind)
            .collect();
        kinds.sort_unstable();
        kinds.dedup();
        let records: Vec<Value> = company()
            .flat_map(|section| {
                section.audit_kinds.iter().map(move |audit| {
                    let mut set = serde_json::json!({"kind": audit.kind, "title": section.title, "name": audit.name});
                    if !audit.filter.is_empty() {
                        set["filter"] = audit
                            .filter
                            .iter()
                            .map(|(field, value)| ((*field).to_owned(), Value::from(*value)))
                            .collect::<serde_json::Map<_, _>>()
                            .into();
                    }
                    set
                })
            })
            .collect();
        vec![PanelSpec {
            id: HISTORY_PANEL.into(),
            embed: "audit.record-history".into(),
            path: HashMap::from([
                ("panel".into(), HISTORY_PANEL.into()),
                ("kinds".into(), kinds.join(",")),
            ]),
            query: HashMap::from([
                ("title".into(), "Customisation changes".into()),
                ("records".into(), Value::from(records).to_string()),
            ]),
        }]
    }
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.columns.from_params(values);
                    self.list =
                        ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)?;
                }
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
            };
            if self.reload_shell {
                self.reload_shell = false;
                return Ok(LiveBody {
                    redirect: Some("/admin/customisations".into()),
                    flash: self.flash.take(),
                    ..LiveBody::default()
                });
            }
            let html = self.render(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: {
                    let mut query = self.list.to_params();
                    query.extend(self.columns.to_params());
                    query
                },
                rows: self.shown,
                ..LiveBody::default()
            })
        })
    }
}
/// The line under the page title, shared with `Page::description` so page search matches it.
const DESCRIPTION: &str = "Customisations are changes your company made to the standard settings.";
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
                .render(request.db, request.scope.ok_or(Error::Unauthorized)?)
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
