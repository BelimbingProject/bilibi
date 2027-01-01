//! The `/workspace/shared-layouts` screen: a company's published workspaces and their
//! role audiences.
//!
//! The route mounts under `ui.workspace.publish`. Publishing and deleting are
//! [`Layouts`] writes that take the sealed scope and check that same
//! capability; these handlers only present the outcome. The tree to publish
//! arrives in `?t=` from the workspace's "Share current tiles" link, so the
//! form only renders when there is one; "Delete" opens the confirmation and
//! writes nothing until it is confirmed.
use crate::agent;
use crate::layouts::{self, Entry, RoleOption};
use crate::web::{audience, columns, Core, SharedActions, WORKSPACE};
use askama::Template;
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    lists::EmptyState,
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    Button, ButtonVariant, Choice, ConfirmDialog, ConfirmPhrase, Field, FlashMap, FlexRow,
    FlexTable, Html, IconButton, ListColumns, MultiSelect, RadioGroup, StatusKind, TableEmpty,
    NO_FLASH,
};
use serde::Deserialize;
use serde_json::json;
use std::{collections::HashMap, sync::Arc};

/// The line under the page title, shared with `Page::description` so page search matches it.
pub(crate) const DESCRIPTION: &str =
    "Share a tiled workspace layout with the company or selected roles.";
const COLUMNS: &[(&str, &str)] = &[("label", "Label"), ("audience", "Audience")];

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Event {
    OpenPublish,
    ClosePublish,
    PublishLayout {
        #[serde(rename = "layout[label]")]
        label: String,
        #[serde(rename = "layout[tree]", default)]
        tree: String,
        #[serde(rename = "layout[roles][]", default)]
        roles: Vec<String>,
        #[serde(rename = "layout[company]", default)]
        company: String,
    },
    DeleteLayout {
        slug: String,
    },
    CancelDeleteLayout,
    ConfirmDeleteLayout {
        #[serde(default)]
        deletion_phrase: String,
    },
    Grid {
        #[serde(flatten)]
        params: HashMap<String, String>,
    },
    #[serde(rename = "clear-flash")]
    ClearFlash {
        key: String,
    },
}

pub(crate) struct SharedPage {
    /// The encoded tree to publish, when the address carries a readable one.
    tree: String,
    label: String,
    roles: Vec<String>,
    companies: Vec<bilibi_tenancy::NamedOrganisation>,
    company: String,
    entries: Vec<Entry>,
    role_options: Vec<RoleOption>,
    columns: KeptColumns,
    show_publish: bool,
    pending_delete: Option<(i64, Entry)>,
    phrase_error: String,
    flash: Option<(StatusKind, String)>,
}

impl SharedPage {
    pub(crate) async fn load(
        db: &Db,
        core: &Core,
        scope: &Scope,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        let tree = query
            .get("t")
            .and_then(|tree| layouts::clean_tree(tree))
            .unwrap_or_default();
        let client = db.get().await?;
        let companies = core
            .layouts
            .parties
            .work_organisations(&**client, scope, &[layouts::PUBLISH])
            .await?;
        let entries = core.layouts.shared(&**client, scope).await?;
        let role_options = layouts::role_options(&**client, scope).await?;
        let show_publish = !tree.is_empty() && !companies.is_empty();
        let columns = KeptColumns::open(
            core.views.clone(),
            db,
            scope,
            "base-tiling-layouts",
            columns("shared-workspaces", COLUMNS)?,
            &Default::default(),
        )
        .await?;
        Ok(Self {
            tree,
            label: String::new(),
            roles: Vec::new(),
            companies,
            company: String::new(),
            entries,
            role_options,
            columns,
            show_publish,
            pending_delete: None,
            phrase_error: String::new(),
            flash: None,
        })
    }

    async fn reload(&mut self, db: &Db, core: &Core, scope: &Scope) -> Result<()> {
        let client = db.get().await?;
        self.companies = core
            .layouts
            .parties
            .work_organisations(&**client, scope, &[layouts::PUBLISH])
            .await?;
        self.entries = core.layouts.shared(&**client, scope).await?;
        self.role_options = layouts::role_options(&**client, scope).await?;
        Ok(())
    }

    fn chosen_company(&self) -> Option<bilibi_party_ids::OrganisationId> {
        match self.companies.as_slice() {
            [only] => Some(only.id),
            many => many
                .iter()
                .find(|company| company.id.get().to_string() == self.company)
                .map(|company| company.id),
        }
    }
    fn flash(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }

    async fn event(
        &mut self,
        db: &mut Db,
        core: &Core,
        scope: &Scope,
        credential: &str,
        event: Event,
    ) -> Result<()> {
        match event {
            Event::OpenPublish => {
                if !self.tree.is_empty() && !self.companies.is_empty() {
                    self.pending_delete = None;
                    self.show_publish = true;
                }
            }
            Event::ClosePublish => {
                self.show_publish = false;
            }
            Event::PublishLayout {
                label,
                tree,
                roles,
                company,
            } => {
                let roles: Vec<String> = roles.into_iter().filter(|r| !r.is_empty()).collect();
                self.label = label.clone();
                self.roles = roles.clone();
                self.company = company;
                let tree = if tree.is_empty() { &self.tree } else { &tree };
                let name = layouts::clean_label(&label);
                let current = self
                    .entries
                    .iter()
                    .find(|entry| Some(&entry.label) == name.as_ref());
                let version = agent::version(current);
                let slug = name
                    .as_deref()
                    .map(|name| layouts::publish_slug(name, current, &self.entries))
                    .unwrap_or_default();
                let Some(company) = self.chosen_company() else {
                    self.flash(StatusKind::Error, "Choose a company to share with.");
                    return Ok(());
                };
                let call = Call {
                    scope,
                    credential,
                    service: "base/tiling.pages",
                    event: "publish_layout",
                    contract: agent::PUBLISH,
                };
                match core.contracts.submit(db, &call, json!({"company_id":company.get(),"label":label,"slug":slug,"tree":tree,"roles":roles,"version":version})).await {
                    Ok(_) => {
                        self.reload(db, core, scope).await?;
                        self.flash(StatusKind::Success, "Shared the workspace.");
                        self.label.clear();
                        self.roles.clear();
                        self.show_publish = false;
                    }
                    Err(ContractError::Backend(Error::Unauthorized)) => return Err(Error::Unauthorized),
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.flash(StatusKind::Error, "You cannot share workspaces.");
                    }
                    Err(ContractError::InvalidInput(fields)) => {
                        let message = fields.into_values().flatten().collect::<Vec<_>>().join(". ");
                        self.flash(StatusKind::Error, message);
                    }
                    Err(ContractError::Backend(Error::Conflict | Error::Stale { .. })) => {
                        self.reload(db, core, scope).await?;
                        self.flash(StatusKind::Error, bilibi_ui::stale_record());
                    }
                    Err(_) => self.flash(StatusKind::Error, "The workspace could not be shared."),
                }
            }
            Event::DeleteLayout { slug } => {
                if let Some(entry) = self.entries.iter().find(|entry| entry.slug == slug) {
                    let company = bilibi_party_ids::OrganisationId::new(entry.company_id)
                        .map_err(|_| Error::Invalid)?;
                    self.show_publish = false;
                    self.phrase_error.clear();
                    self.pending_delete = Some((company.get(), entry.clone()));
                }
            }
            Event::CancelDeleteLayout => {
                self.pending_delete = None;
                self.phrase_error.clear();
            }
            Event::ConfirmDeleteLayout { deletion_phrase } => {
                let Some((company, entry)) = self.pending_delete.take() else {
                    self.flash(StatusKind::Error, "You cannot manage shared workspaces.");
                    return Ok(());
                };
                let version = agent::version(Some(&entry));
                let call_scope = scope.clone().presenting_deletion_phrase(&deletion_phrase);
                let call = Call {
                    scope: &call_scope,
                    credential,
                    service: "base/tiling.pages",
                    event: "confirm_delete_layout",
                    contract: agent::WITHDRAW,
                };
                match core
                    .contracts
                    .submit(
                        db,
                        &call,
                        json!({"company_id":company,"slug":entry.slug,"version":version}),
                    )
                    .await
                {
                    Ok(_) => {
                        self.phrase_error.clear();
                        self.reload(db, core, scope).await?;
                    }
                    Err(ContractError::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized)
                    }
                    Err(ContractError::Backend(Error::Refused(line))) => {
                        self.phrase_error = line;
                        self.pending_delete = Some((company, entry));
                    }
                    Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                        self.flash(StatusKind::Error, "You cannot manage shared workspaces.");
                    }
                    Err(
                        ContractError::Backend(Error::Conflict | Error::Stale { .. })
                        | ContractError::NotFound,
                    ) => {
                        self.reload(db, core, scope).await?;
                        self.flash(StatusKind::Error, bilibi_ui::stale_record());
                    }
                    Err(_) => {
                        self.flash(
                            StatusKind::Error,
                            "The shared workspace could not be deleted.",
                        );
                    }
                }
            }
            Event::Grid { params } => {
                let _ = self.columns.handle(db, scope, &params).await;
            }
            Event::ClearFlash { key } => {
                if self
                    .flash
                    .as_ref()
                    .is_some_and(|(kind, _)| kind.name() == key)
                {
                    self.flash = None;
                }
            }
        }
        Ok(())
    }

    pub(crate) fn render(&self) -> Result<String> {
        let internal = |_| Error::Internal;
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                StatusKind::Error => flash.error = message,
                StatusKind::Warning => flash.warning = message,
                StatusKind::Info => flash.info = message,
            }
        }
        let mut label = Field::in_form("layout", "label")
            .label("Label")
            .hint("Example: Sales workspace")
            .value(self.label.clone())
            .required();
        label.attrs.autofocus = true;
        let roles = MultiSelect::in_form("layout", "roles")
            .id("shared-workspace-roles")
            .label("Limit to roles")
            .placeholder("Everyone in this company")
            .selection_label(":count role selected|:count roles selected")
            .options(
                self.role_options
                    .iter()
                    .map(|role| Choice::from((role.name.clone(), role.code.clone())))
                    .collect(),
            )
            .values(self.roles.clone());
        let company = (self.companies.len() > 1).then(|| {
            RadioGroup::in_form(
                "layout",
                "company",
                self.companies
                    .iter()
                    .map(|company| {
                        Choice::from((company.name.clone(), company.id.get().to_string()))
                    })
                    .collect(),
            )
            .label("Company")
            .value(self.company.clone())
            .required()
        });
        let mut rows = Vec::new();
        for entry in &self.entries {
            let slug = &entry.slug;
            let mut row = FlexRow::new(slug.clone());
            row.dom_id = Some(format!("shared-workspace-{slug}"));
            row.slots.insert("label".into(), Html::text(&entry.label));
            row.slots
                .insert("audience".into(), Html::text(&audience(entry)));
            row.actions = Html::render(&SharedActions {
                open_id: &format!("shared-workspace-open-{slug}"),
                open_href: &format!("{WORKSPACE}/shared/{slug}"),
                action: Html::render(&IconButton {
                    id: &format!("shared-workspace-delete-{slug}"),
                    event: "delete_layout",
                    name: "slug",
                    value: slug,
                    title: "Delete layout",
                    ..IconButton::delete("Delete layout")
                })
                .map_err(internal)?,
            })
            .map_err(internal)?;
            rows.push(row);
        }
        let mut table = FlexTable::new("shared-workspaces", self.columns.flex_columns(), rows);
        self.columns.apply_to(&mut table);
        table.caption = "Shared workspaces";
        table.actions = true;
        table.framed = false;
        if self.entries.is_empty() {
            table.empty = Some(TableEmpty::State(if self.companies.is_empty() {
                EmptyState::missing(
                    "No company to share with",
                    "Your roles do not let you share workspaces in any company.",
                )
                .id("shared-workspaces-no-company")
            } else {
                EmptyState::missing(
                    "No shared workspaces",
                    "Arrange pages in a workspace, then share it here.",
                )
            }));
        }
        let header_actions = if self.companies.is_empty() {
            Html::EMPTY
        } else if self.tree.is_empty() {
            Html::render(&Button {
                id: "shared-workspace-start",
                href: WORKSPACE,
                body: Html::text("Open workspace"),
                ..Button::default()
            })
            .map_err(internal)?
        } else {
            Html::render(&Button {
                id: "shared-workspace-open-publish",
                variant: ButtonVariant::Primary,
                button_type: "button",
                event: "open_publish",
                body: Html::text("Share current tiles"),
                ..Button::default()
            })
            .map_err(internal)?
        };
        let mut publish_actions = Html::render(&Button {
            id: "shared-workspace-cancel",
            button_type: "button",
            event: "close_publish",
            body: Html::text("Cancel"),
            ..Button::default()
        })
        .map_err(internal)?;
        publish_actions.push(
            &Html::render(&Button {
                id: "shared-workspace-publish",
                variant: ButtonVariant::Primary,
                button_type: "submit",
                working: "Publishing…",
                body: Html::text("Publish"),
                ..Button::default()
            })
            .map_err(internal)?,
        );
        let show_publish = self.show_publish
            && !self.tree.is_empty()
            && !self.companies.is_empty()
            && self.pending_delete.is_none();
        let delete_dialog = match &self.pending_delete {
            Some((_, entry)) => {
                let detail = withdraw_detail(entry.roles.len());
                ConfirmDialog {
                    id: "shared-workspace-delete-confirmation",
                    consequence: &format!("Delete “{}”?", entry.label),
                    detail: &detail,
                    confirm: "Delete",
                    working: "Deleting…",
                    confirm_event: "confirm_delete_layout",
                    cancel_event: "cancel_delete_layout",
                }
                .typed(
                    &ConfirmPhrase::new(
                        "shared-workspace-delete-phrase",
                        bilibi_tenancy::deletion_phrase(&entry.label),
                    )
                    .error(&self.phrase_error),
                )
                .map_err(internal)?
            }
            None => Html::EMPTY,
        };
        SharedView {
            flash,
            header_actions,
            show_publish,
            publish_actions,
            company,
            tree: &self.tree,
            label,
            roles,
            table: Html::render(&table).map_err(internal)?,
            delete_dialog,
        }
        .render()
        .map_err(internal)
    }
}

pub(crate) fn withdraw_detail(roles: usize) -> String {
    match roles {
        0 => "Removed for everyone in this company, and cannot be restored.".to_owned(),
        1 => "Removed for 1 role in this company, and cannot be restored.".to_owned(),
        n => format!("Removed for {n} roles in this company, and cannot be restored."),
    }
}

#[derive(Template)]
#[template(path = "shared_layouts.html")]
struct SharedView<'a> {
    flash: FlashMap<'a>,
    header_actions: Html,
    show_publish: bool,
    publish_actions: Html,
    company: Option<RadioGroup>,
    tree: &'a str,
    label: Field,
    roles: MultiSelect,
    table: Html,
    delete_dialog: Html,
}

#[derive(Template)]
#[template(path = "workspace_layouts.html")]
struct LayoutsDialog {
    shared: Html,
    can_publish: bool,
    publish_href: Option<String>,
}

/// The company workspaces dialog inside `/workspace` (`entries` is `None` when
/// the session has no current desk).
pub(crate) fn layouts_dialog(
    entries: Option<&[Entry]>,
    columns: &ListColumns,
    can_publish: bool,
    has_tiles: bool,
    publish_href: String,
) -> Result<Html> {
    let internal = |_| Error::Internal;
    let list = entries.unwrap_or_default();
    let mut shared_rows = Vec::new();
    for entry in list {
        let slug = &entry.slug;
        let mut row = FlexRow::new(slug.clone());
        row.dom_id = Some(format!("workspace-shared-{slug}"));
        row.slots.insert("label".into(), Html::text(&entry.label));
        row.slots
            .insert("audience".into(), Html::text(&audience(entry)));
        row.actions = Html::render(&SharedActions {
            open_id: &format!("workspace-shared-open-{slug}"),
            open_href: &format!("{WORKSPACE}/shared/{slug}"),
            action: Html::EMPTY,
        })
        .map_err(internal)?;
        shared_rows.push(row);
    }
    let mut shared = FlexTable::new(
        "workspace-shared-table",
        columns.flex_columns(),
        shared_rows,
    );
    columns.apply_to(&mut shared);
    shared.event = "shared_grid";
    shared.caption = "Shared with you";
    shared.actions = true;
    if list.is_empty() {
        shared.empty = Some(TableEmpty::State(if entries.is_none() {
            EmptyState::missing(
                "No company to share with",
                "Your roles do not reach any company's shared workspaces.",
            )
        } else {
            EmptyState::missing("No shared workspaces", "")
        }));
    }
    let shared = Html::render(&shared).map_err(internal)?;
    let can_publish = can_publish && entries.is_some();
    Html::render(&LayoutsDialog {
        shared,
        can_publish,
        publish_href: (can_publish && has_tiles).then_some(publish_href),
    })
    .map_err(internal)
}

pub(crate) struct Mounted {
    core: Arc<Core>,
    page: SharedPage,
}
impl Mounted {
    pub(crate) fn new(core: Arc<Core>, page: SharedPage) -> Self {
        Self { core, page }
    }
}

impl LiveState<Scope, Error> for Mounted {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let before = self.page.flash.clone();
            match request.input {
                LiveInput::Refresh => {
                    self.page
                        .reload(request.db, &self.core, request.scope)
                        .await?
                }
                LiveInput::Params(values) => {
                    let flash = self.page.flash.take();
                    let columns = self.page.columns.clone();
                    self.page =
                        SharedPage::load(request.db, &self.core, request.scope, values).await?;
                    self.page.flash = flash;
                    self.page.columns = columns;
                }
                LiveInput::Event(value) => {
                    let event: Event =
                        serde_json::from_value(value.clone()).map_err(|_| Error::Invalid)?;
                    self.page
                        .event(
                            request.db,
                            &self.core,
                            request.scope,
                            request.credential,
                            event,
                        )
                        .await?;
                }
            }
            let notice = self
                .page
                .flash
                .clone()
                .filter(|_| self.page.flash != before);
            let mut query = HashMap::new();
            if !self.page.tree.is_empty() {
                query.insert("t".to_owned(), self.page.tree.clone());
            }
            Ok(LiveBody {
                html: self.page.render()?,
                query,
                notice,
                rows: self.page.entries.len(),
                ..LiveBody::default()
            })
        })
    }
}
