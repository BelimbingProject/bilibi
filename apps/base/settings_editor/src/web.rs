//! `/system/settings`, the settings editor page. The screen owns no rules: `form` decides what a
//! field is, whether it is inherited, what clearing means and what a secret may
//! show; this renders that and hands submissions back.
//!
//! Platform operators with `base.settings.global.manage` keep full access across
//! Global, This tenant and manageable companies (`base.settings.company.manage`).
//! Staff without `base.settings.global.manage` who hold a module's declared
//! `manage_capability` in an operating company (`PartyProofs::work_target`) see
//! and edit only those delegated company-scoped settings for that company,
//! reproven on every read, scope switch and mutation transaction.
use crate::{
    access::{self, COMPANY_ARCHIVED, COMPANY_DENIED, PLATFORM_DENIED},
    controls::{
        build_row, displayed, inline_block, render, render_toolbar, restore_dialog, scope_options,
        withheld_wording, RowArgs, SettingsView,
    },
    form::{self, Field, Mode, Plan, Step},
    operator_agent::{self, IMAGE_REMOVE, IMAGE_SET, SETTINGS_RESTORE, SETTING_CLEAR, SETTING_SET},
    reveal::{self, Refusal, Reveal},
    ImageSetting, COMPANY_MANAGE, COMPANY_RESTORE, COMPANY_SET, GLOBAL_MANAGE,
};
use askama::Template;
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_authz::authorize_operator;
use bilibi_database::{Db, Error, MutationBoundary, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::{ScopeKind, Settings, Target};
use bilibi_step_up::StepUp;
use bilibi_tenancy::{NamedOrganisation, PartyProofs, Scope};
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    BuiltinColumn, Button, ColumnsOutcome, CommitStatus, EmptyState, Filter, FlashMap, FlexTable,
    Header, Html, ListColumns, ListSpec, ListState, Pagination, SortDir, StatusKind, UploadSpec,
    Uploads,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

const TITLE: &str = "System Settings";
const COLUMNS: [(&str, &str); 4] = [
    ("setting", "Setting"),
    ("value", "Value"),
    ("scope", "Applies to"),
    ("area", "Area"),
];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    Arc::new(ListSpec {
        sortable: COLUMNS
            .iter()
            .map(|(key, _)| ((*key).into(), SortDir::Asc))
            .collect(),
        default_sort: Some("setting".into()),
        filters: [
            ("company".into(), Filter::string(GLOBAL)),
            ("area".into(), Filter::string("")),
            ("module".into(), Filter::string("")),
            // Comma-separated setting keys. A token that ends with `.` matches
            // that prefix (`finance.einvoice.supplier.`), so one card can open
            // only its own settings.
            ("keys".into(), Filter::string("")),
        ]
        .into(),
        omit_defaults: true,
        ..ListSpec::default()
    })
});
fn list(values: &HashMap<String, String>) -> Result<ListState> {
    ListState::parse(values, SPEC.clone()).map_err(|_| Error::Internal)
}

const COMPANY_GONE: &str =
    "That company is no longer available. Choose another company or settings scope.";
const UNAVAILABLE: &str = "Settings are unavailable; nothing was changed.";
/// The scope picker's values besides a company id.
pub(super) const GLOBAL: &str = "global";
pub(super) const TENANT: &str = "tenant";
pub(super) const GLOBAL_LABEL: &str = "Global";
pub(super) const TENANT_LABEL: &str = "This tenant";

/// The picked settings scope. A company is an id, never a proof.
pub(super) enum Picked {
    Global,
    /// The actor's own tenant: the defaults its companies inherit.
    Tenant,
    Company(NamedOrganisation),
}
impl Picked {
    /// The picker's value: `global`, `tenant` or the company id.
    pub(super) fn value(&self) -> String {
        match self {
            Picked::Global => GLOBAL.into(),
            Picked::Tenant => TENANT.into(),
            Picked::Company(company) => company.id.get().to_string(),
        }
    }
    pub(super) fn company(&self) -> Option<&NamedOrganisation> {
        match self {
            Picked::Company(company) => Some(company),
            _ => None,
        }
    }
    /// The scope as the picker and the Applies to column name it.
    pub(super) fn label(&self) -> &str {
        match self {
            Picked::Global => GLOBAL_LABEL,
            Picked::Tenant => TENANT_LABEL,
            Picked::Company(company) => &company.name,
        }
    }
    /// The scope's name in audit actions: `settings.<name>.save`, `.restore`.
    fn audit_name(&self) -> &'static str {
        match self {
            Picked::Global => "global",
            Picked::Tenant => "tenant",
            Picked::Company(_) => "company",
        }
    }
}

pub(crate) const PAGES: &str = "base/settings_editor.pages";

pub struct Core {
    pub settings: Arc<Settings>,
    pub boundary: Arc<MutationBoundary>,
    pub parties: Arc<PartyProofs>,
    pub step_up: Arc<StepUp>,
    pub media: Arc<bilibi_media::Media>,
    pub contracts: Arc<PageContracts>,
    pub images: HashMap<&'static str, &'static ImageSetting>,
    pub choices: HashMap<&'static str, &'static crate::ChoiceSetting>,
    pub panels: HashMap<&'static str, &'static crate::ImagePanel>,
}
pub struct Pages(Arc<Core>);
impl Pages {
    pub fn new(core: Core) -> Self {
        Self(Arc::new(core))
    }
}

struct Editor {
    core: Arc<Core>,
    operator: bool,
    default_company: String,
    flash: Option<(StatusKind, String)>,
    /// The overrides the restore dialog counted; restore acts on these only.
    pending_restore: Option<Vec<String>>,
    events: Vec<(&'static str, Value)>,
    picked: Picked,
    /// The text typed into the scope picker; its companies are found for it.
    company_query: String,
    list: ListState,
    columns: ListColumns,
    editing: Option<String>,
    row_status: CommitStatus,
    /// The one line under the boxes after a refused submit. Empty when none.
    step_up_error: String,
    /// Which form owns `step_up_error`: `save`, `reveal`, or `restore`.
    step_up_where: &'static str,
    draft: Option<String>,
    uploads: Uploads,
}

pub(super) const IMAGE_UPLOAD: &str = "identity_image";
pub(super) const IMAGE_TYPES: [&str; 7] = [
    ".png",
    ".jpg",
    ".jpeg",
    ".webp",
    "image/png",
    "image/jpeg",
    "image/webp",
];

impl Editor {
    async fn open(
        core: Arc<Core>,
        values: &HashMap<String, String>,
        db: &Db,
        scope: &Scope,
    ) -> Result<Self> {
        let upload_limit = core
            .images
            .values()
            .map(|image| image.max_bytes)
            .max()
            .unwrap_or(1);
        let uploads = Uploads::new(std::iter::once(
            UploadSpec::new(IMAGE_UPLOAD, upload_limit).accept(IMAGE_TYPES),
        ));
        let explicit = values.get("company").is_some_and(|v| !v.is_empty());
        let (operator, default_company, picked) = {
            let client = db.get().await?;
            if access::is_operator_manager(&**client, scope).await? {
                (true, GLOBAL.to_owned(), Picked::Global)
            } else {
                let company = access::default_delegated_company(
                    &**client,
                    &core.settings,
                    &core.parties,
                    scope,
                )
                .await?
                .ok_or(Error::Forbidden)?;
                let id = company.id.get().to_string();
                (false, id, Picked::Company(company))
            }
        };
        let mut editor = Self {
            core,
            operator,
            default_company,
            flash: None,
            pending_restore: None,
            events: Vec::new(),
            picked,
            company_query: String::new(),
            list: list(values)?,
            // no table: each row is a setting declared in code; its stored value depends on the chosen level
            columns: ListColumns::mount(
                "settings-table",
                COLUMNS
                    .iter()
                    .map(|(key, label)| BuiltinColumn::new(key, label).sortable(key))
                    .collect(),
            )
            .map_err(|_| Error::Internal)?,
            editing: None,
            row_status: CommitStatus::None,
            step_up_error: String::new(),
            step_up_where: "",
            draft: None,
            uploads,
        };
        if !editor.operator && !explicit {
            editor
                .list
                .filters
                .insert("company".into(), editor.default_company.clone());
        }
        editor.apply_scope(db, scope).await?;
        Ok(editor)
    }
    fn flash(&mut self, kind: StatusKind, message: impl Into<String>) {
        self.flash = Some((kind, message.into()));
    }
    fn target(&self) -> Target {
        match &self.picked {
            Picked::Global => Target::Global,
            Picked::Tenant => Target::Tenant,
            Picked::Company(company) => Target::Company(company.id),
        }
    }
    /// Moves to `picked`, leaving any editor, message or restore of the last.
    fn pick(&mut self, picked: Picked) {
        self.list.filters.insert("company".into(), picked.value());
        self.picked = picked;
        self.editing = None;
        self.flash = None;
        self.pending_restore = None;
        self.step_up_error.clear();
        self.step_up_where = "";
        self.uploads.clear(IMAGE_UPLOAD);
    }
    /// Whose value a row shows: the picked scope when it holds its own, else
    /// the scope it is inherited from, so no edit is made to the wrong scope.
    fn applies_to(&self, field: &Field) -> String {
        let named = |kind: ScopeKind| match kind {
            ScopeKind::Global => GLOBAL_LABEL,
            ScopeKind::Tenant => TENANT_LABEL,
            ScopeKind::Company => "Company",
            ScopeKind::User => "User",
        };
        if field.overridden {
            self.picked.label().to_owned()
        } else if let Some(source) = field.source {
            format!("{} (inherited)", named(source))
        } else if matches!(self.picked, Picked::Global) {
            "Global (default)".to_owned()
        } else {
            "Default (inherited)".to_owned()
        }
    }

    /// Operation keys a save or restore of `field` will actually require.
    fn save_keys<'a>(&'a self, field: &Field) -> Vec<&'a str> {
        let mut keys = Vec::new();
        if let Some(guard) = self.core.step_up.guarding_setting(field.key) {
            keys.push(guard.operation.key);
        }
        if field.encrypted() && !self.operator {
            keys.push(match &self.picked {
                Picked::Company(_) => crate::COMPANY_SECRET_CHANGE,
                _ => crate::TENANT_SECRET_CHANGE,
            });
        }
        keys
    }

    async fn plan(&mut self, db: &Db, scope: &Scope) -> Result<Plan> {
        let client = db.get().await?;
        self.operator = access::is_operator_manager(&**client, scope).await?;
        if self.operator {
            return form::plan(
                &**client,
                &self.core.settings,
                scope,
                self.target(),
                Mode::Operator,
                &self.core.choices,
            )
            .await;
        }
        let Picked::Company(company) = &self.picked else {
            return Err(Error::Forbidden);
        };
        let id = company.id;
        match access::prove_delegated_company(
            &**client,
            &self.core.settings,
            &self.core.parties,
            scope,
            id,
        )
        .await
        {
            Ok((named, proved)) => {
                self.picked = Picked::Company(named);
                form::plan(
                    &**client,
                    &self.core.settings,
                    scope,
                    Target::Company(id),
                    Mode::Delegated(proved),
                    &self.core.choices,
                )
                .await
            }
            Err(Error::Forbidden) => {
                let Some(other) = access::default_delegated_company(
                    &**client,
                    &self.core.settings,
                    &self.core.parties,
                    scope,
                )
                .await?
                .filter(|other| other.id != id) else {
                    return Err(Error::Forbidden);
                };
                let other_id = other.id;
                let (_, proved) = access::prove_delegated_company(
                    &**client,
                    &self.core.settings,
                    &self.core.parties,
                    scope,
                    other_id,
                )
                .await?;
                self.default_company = other_id.get().to_string();
                self.pick(Picked::Company(other));
                self.flash(StatusKind::Error, COMPANY_DENIED);
                form::plan(
                    &**client,
                    &self.core.settings,
                    scope,
                    Target::Company(other_id),
                    Mode::Delegated(proved),
                    &self.core.choices,
                )
                .await
            }
            Err(Error::NotFound) => {
                let Some(other) = access::default_delegated_company(
                    &**client,
                    &self.core.settings,
                    &self.core.parties,
                    scope,
                )
                .await?
                else {
                    return Err(Error::Forbidden);
                };
                let other_id = other.id;
                let (_, proved) = access::prove_delegated_company(
                    &**client,
                    &self.core.settings,
                    &self.core.parties,
                    scope,
                    other_id,
                )
                .await?;
                self.default_company = other_id.get().to_string();
                self.pick(Picked::Company(other));
                self.flash(StatusKind::Error, COMPANY_GONE);
                form::plan(
                    &**client,
                    &self.core.settings,
                    scope,
                    Target::Company(other_id),
                    Mode::Delegated(proved),
                    &self.core.choices,
                )
                .await
            }
            Err(error) => Err(error),
        }
    }
    async fn fallback_missing_company(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        if self.operator {
            self.pick(Picked::Global);
            return Ok(());
        }
        let client = db.get().await?;
        let Some(other) = access::default_delegated_company(
            &**client,
            &self.core.settings,
            &self.core.parties,
            scope,
        )
        .await?
        else {
            return Err(Error::Forbidden);
        };
        self.default_company = other.id.get().to_string();
        self.pick(Picked::Company(other));
        Ok(())
    }
    /// Authorizes the current scope (logged) before any write; an archived
    /// company is read-only and the page says so rather than blaming a
    /// permission. Every write also rechecks inside its mutation transaction.
    async fn writable(&mut self, db: &Db, scope: &Scope) -> Result<bool> {
        let outcome = {
            let client = db.get().await?;
            self.operator = access::is_operator_manager(&**client, scope).await?;
            if self.operator {
                match authorize_operator(&**client, scope, GLOBAL_MANAGE).await {
                    Ok(_) => {}
                    Err(Error::Forbidden) => {
                        return Ok({
                            self.flash(StatusKind::Error, PLATFORM_DENIED);
                            false
                        })
                    }
                    Err(error) => return Err(error),
                }
                match &self.picked {
                    Picked::Global | Picked::Tenant => Ok(None),
                    Picked::Company(company) => {
                        match self
                            .core
                            .parties
                            .organisation_target(&**client, scope, company.id, COMPANY_MANAGE)
                            .await
                        {
                            Ok(_) => match self
                                .core
                                .parties
                                .organisation(&**client, scope, company.id)
                                .await
                            {
                                Ok(_) => Ok(None),
                                Err(Error::Forbidden) => Ok(Some((false, COMPANY_ARCHIVED))),
                                Err(Error::NotFound) => Ok(Some((true, COMPANY_GONE))),
                                Err(error) => Err(error),
                            },
                            Err(Error::Forbidden) => Ok(Some((false, COMPANY_DENIED))),
                            Err(Error::NotFound) => Ok(Some((true, COMPANY_GONE))),
                            Err(error) => Err(error),
                        }
                    }
                }
            } else {
                let Picked::Company(company) = &self.picked else {
                    self.flash(StatusKind::Error, PLATFORM_DENIED);
                    return Ok(false);
                };
                match access::prove_delegated_company(
                    &**client,
                    &self.core.settings,
                    &self.core.parties,
                    scope,
                    company.id,
                )
                .await
                {
                    Ok(_) => match self
                        .core
                        .parties
                        .organisation(&**client, scope, company.id)
                        .await
                    {
                        Ok(_) => Ok(None),
                        Err(Error::Forbidden) => Ok(Some((false, COMPANY_ARCHIVED))),
                        Err(Error::NotFound) => Ok(Some((true, COMPANY_GONE))),
                        Err(error) => Err(error),
                    },
                    Err(Error::Forbidden) => Ok(Some((false, COMPANY_DENIED))),
                    Err(Error::NotFound) => Ok(Some((true, COMPANY_GONE))),
                    Err(error) => Err(error),
                }
            }
        }?;
        if let Some((missing, message)) = outcome {
            if missing {
                self.fallback_missing_company(db, scope).await?;
            }
            self.flash(StatusKind::Error, message);
            return Ok(false);
        }
        Ok(true)
    }
    /// `switch_scope`: the picked id is reproved as a manageable target now,
    /// and an archived company is refused rather than opened read-only, so
    /// the page never switches to a scope it cannot write.
    async fn switch(&mut self, db: &Db, scope: &Scope, id: &str) -> Result<()> {
        let Some(id) = id.parse().ok().and_then(|id| OrganisationId::new(id).ok()) else {
            self.flash(StatusKind::Error, "Choose an available settings scope.");
            return Ok(());
        };
        let client = db.get().await?;
        self.operator = access::is_operator_manager(&**client, scope).await?;
        let company = if self.operator {
            match self
                .core
                .parties
                .organisation_target(&**client, scope, id, COMPANY_MANAGE)
                .await
            {
                Ok(company) => company,
                Err(Error::Forbidden) | Err(Error::NotFound) => {
                    self.flash(StatusKind::Error, COMPANY_DENIED);
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        } else {
            match access::prove_delegated_company(
                &**client,
                &self.core.settings,
                &self.core.parties,
                scope,
                id,
            )
            .await
            {
                Ok((company, _)) => company,
                Err(Error::Forbidden) | Err(Error::NotFound) => {
                    self.flash(StatusKind::Error, COMPANY_DENIED);
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        };
        if company.archived {
            self.flash(StatusKind::Error, COMPANY_ARCHIVED);
            return Ok(());
        }
        self.pick(Picked::Company(company));
        Ok(())
    }

    async fn apply_scope(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        self.operator = {
            let client = db.get().await?;
            access::is_operator_manager(&**client, scope).await?
        };
        let wanted = self
            .list
            .filters
            .get("company")
            .cloned()
            .unwrap_or_else(|| {
                if self.operator {
                    GLOBAL.into()
                } else {
                    self.default_company.clone()
                }
            });
        if wanted != self.picked.value() {
            match wanted.as_str() {
                GLOBAL if self.operator => self.pick(Picked::Global),
                TENANT if self.operator => self.pick(Picked::Tenant),
                GLOBAL | TENANT => self.flash(StatusKind::Error, PLATFORM_DENIED),
                // A refused company keeps the scope already shown.
                id => self.switch(db, scope, id).await?,
            }
        }
        self.list
            .filters
            .insert("company".into(), self.picked.value());
        Ok(())
    }

    async fn submit_contract(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
    ) -> Result<Value> {
        let call = Call {
            scope,
            credential,
            service: PAGES,
            event,
            contract,
        };
        self.core
            .contracts
            .submit(db, &call, input)
            .await
            .map_err(operator_agent::map_page_error)
    }

    fn finish_row_save(&mut self) {
        if let Some((kind, message)) = &self.flash {
            if *kind == StatusKind::Error {
                self.row_status = CommitStatus::Error(message.clone());
            } else {
                self.draft = None;
                self.editing = None;
            }
        }
    }

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        payload: &Value,
    ) -> Result<()> {
        let get = |key: &str| payload.get(key).and_then(Value::as_str);
        let event = get("type").ok_or(Error::Invalid)?;
        let post = bilibi_ui::StepUpCode::posted(payload);
        let presented = bilibi_step_up::present_inline(scope, post.code, post.method);
        let step_scope = &presented;
        match event {
            "clear-flash" => self.flash = None,
            "filters" => {
                let posted = bilibi_ui::params::form_values_checked(
                    payload,
                    "filters",
                    bilibi_ui::params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                if let Some(typed) = posted.get("company_search") {
                    self.company_query.clone_from(typed);
                }
                let cleared_company = posted.get("company").is_some_and(String::is_empty);
                self.list.apply_filters(&posted);
                if !self.operator && cleared_company {
                    self.list
                        .filters
                        .insert("company".into(), self.default_company.clone());
                }
                self.apply_scope(db, scope).await?;
            }
            "page" => self.list.put_page(get("page")),
            "grid" => {
                if let ColumnsOutcome::Sort(key) = self.columns.handle(
                    &bilibi_ui::params::string_values_checked(
                        payload,
                        bilibi_ui::params::FIELD_LIMIT,
                    )
                    .map_err(Error::refused)?,
                ) {
                    self.list.next_sort(&key);
                }
            }
            "edit_setting" => {
                self.draft = None;
                self.uploads.clear(IMAGE_UPLOAD);
                let plan = self.plan(db, scope).await?;
                if let Some(field) = plan.field(get("key").unwrap_or_default()) {
                    self.editing = Some(field.key.into());
                    self.row_status = CommitStatus::None;
                }
            }
            "cancel_setting" => {
                self.pending_restore = None;
                self.draft = None;
                self.editing = None;
                self.row_status = CommitStatus::None;
                self.step_up_error.clear();
                self.step_up_where = "";
                self.uploads.clear(IMAGE_UPLOAD);
            }
            "save_settings" | "save_secret_setting" => {
                self.row_status = CommitStatus::None;
                match self
                    .save(
                        db,
                        step_scope,
                        credential,
                        payload,
                        event == "save_secret_setting",
                    )
                    .await
                {
                    Err(error) => self.note_step_up(error, "save", post.field_posted)?,
                    Ok(()) => {
                        self.step_up_error.clear();
                        self.step_up_where = "";
                        self.finish_row_save();
                    }
                }
            }
            "save_image_setting" => {
                match self
                    .write_image(
                        db,
                        step_scope,
                        credential,
                        get("key").unwrap_or_default(),
                        true,
                    )
                    .await
                {
                    Err(error) => self.note_step_up(error, "save", post.field_posted)?,
                    Ok(()) => {
                        self.step_up_error.clear();
                        self.step_up_where = "";
                    }
                }
            }
            "remove_image_setting" => {
                match self
                    .write_image(
                        db,
                        step_scope,
                        credential,
                        get("key").unwrap_or_default(),
                        false,
                    )
                    .await
                {
                    Err(error) => self.note_step_up(error, "save", post.field_posted)?,
                    Ok(()) => {
                        self.step_up_error.clear();
                        self.step_up_where = "";
                    }
                }
            }
            "request_restore" => {
                let plan = self.plan(db, scope).await?;
                let target = self.target();
                let restorable: Vec<String> = plan
                    .fields
                    .iter()
                    .filter(|field| field.restorable(target))
                    .map(|field| field.key.to_owned())
                    .collect();
                let kept = plan
                    .fields
                    .iter()
                    .filter(|field| field.overridden && !field.restorable(target))
                    .count();
                if restorable.is_empty() {
                    self.flash(StatusKind::Info, form::restored_message(0, kept));
                } else {
                    self.flash = None;
                    self.step_up_error.clear();
                    self.step_up_where = "";
                    self.pending_restore = Some(restorable);
                }
            }
            "cancel_restore" => {
                self.pending_restore = None;
                self.step_up_error.clear();
                self.step_up_where = "";
            }
            "restore_defaults" => match self.restore(db, step_scope, credential).await {
                Err(error) => self.note_step_up(error, "restore", post.field_posted)?,
                Ok(()) => {
                    self.step_up_error.clear();
                    self.step_up_where = "";
                }
            },
            "switch_scope" => match get("scope[company_id]") {
                Some(GLOBAL) if self.operator => self.pick(Picked::Global),
                Some(TENANT) if self.operator => self.pick(Picked::Tenant),
                Some(GLOBAL | TENANT) => self.flash(StatusKind::Error, PLATFORM_DENIED),
                Some(id) => self.switch(db, scope, id).await?,
                None => self.flash(StatusKind::Error, "Choose an available settings scope."),
            },
            "request_secret_reveal" => {
                let key = get("key").unwrap_or_default();
                let plan = self.plan(db, scope).await?;
                let target = self.target();
                let operator = self.operator;
                let offered = {
                    let client = db.get().await?;
                    plan.field(key).is_some_and(Field::revealable)
                        && reveal::available(
                            &**client,
                            &plan,
                            &self.core.settings,
                            scope,
                            operator,
                            target,
                        )
                        .await?
                };
                if offered {
                    db.release();
                    if let Err(error) = self.reveal(db, step_scope, &plan, key).await {
                        self.editing = Some(key.to_owned());
                        self.note_step_up(error, "reveal", post.field_posted)?;
                    } else {
                        self.step_up_error.clear();
                        self.step_up_where = "";
                    }
                } else {
                    let client = db.get().await?;
                    // Even a forged request is recorded as a refused reveal.
                    reveal::refuse(&**client, scope, target, key).await?;
                    self.flash(StatusKind::Error, "Stored value cannot be shown.");
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn write_image(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        key: &str,
        upload: bool,
    ) -> Result<()> {
        self.row_status = CommitStatus::None;
        if !self.writable(db, scope).await? {
            return Ok(());
        }
        let plan = self.plan(db, scope).await?;
        let (Some(field), Some(&image)) = (plan.field(key), self.core.images.get(key)) else {
            return Ok(());
        };
        if !self.operator {
            return self
                .refused(
                    db,
                    scope,
                    Error::refused("Only platform operators change images."),
                    Some(field),
                )
                .await;
        }
        let (event, contract, input, ok_msg) = if upload {
            let Some(file) = self.uploads.consume(IMAGE_UPLOAD).into_iter().next() else {
                self.flash(StatusKind::Error, "Choose a PNG, JPEG or WebP image first.");
                self.row_status =
                    CommitStatus::Error("Choose a PNG, JPEG or WebP image first.".into());
                return Ok(());
            };
            let asset = crate::image_panel::store(&self.core, db, scope, image, file).await;
            let asset = match asset {
                Ok(asset) => asset,
                Err(message) => {
                    self.flash(StatusKind::Error, message);
                    self.row_status = CommitStatus::Error(message.into());
                    return Ok(());
                }
            };
            (
                "save_image_setting",
                IMAGE_SET,
                operator_agent::scope_input(
                    self.target(),
                    json!({ "key": field.key, "asset_id": asset.id }),
                ),
                format!("{} uploaded.", field.editor.label),
            )
        } else {
            (
                "remove_image_setting",
                IMAGE_REMOVE,
                operator_agent::scope_input(self.target(), json!({ "key": field.key })),
                format!("{} removed.", field.editor.label),
            )
        };
        if let Err(error) = self
            .submit_contract(db, scope, credential, event, contract, input)
            .await
        {
            return self.refused(db, scope, error, Some(field)).await;
        }
        self.uploads.clear(IMAGE_UPLOAD);
        self.flash(StatusKind::Success, ok_msg);
        self.editing = None;
        Ok(())
    }

    /// The agent contract and input for one non-secret field change: the
    /// operator contracts for operators, the company contracts for delegated staff.
    fn setting_call(&self, field: &Field, clear: bool, submitted: &str) -> (&'static str, Value) {
        let body = if clear {
            json!({ "key": field.key })
        } else {
            json!({ "key": field.key, "value": submitted })
        };
        match (self.operator, self.target()) {
            (false, Target::Company(id)) => {
                let mut body = body;
                body["company_id"] = json!(id.get());
                (if clear { COMPANY_RESTORE } else { COMPANY_SET }, body)
            }
            (_, target) => (
                if clear { SETTING_CLEAR } else { SETTING_SET },
                operator_agent::scope_input(target, body),
            ),
        }
    }

    async fn save(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        payload: &Value,
        secret_event: bool,
    ) -> Result<()> {
        if !self.writable(db, scope).await? {
            return Ok(());
        }
        let plan = self.plan(db, scope).await?;
        let Some(field) = plan
            .fields
            .iter()
            .find(|field| self.editing.as_deref() == Some(field.key))
        else {
            return Ok(());
        };
        let Some(submitted) = form::submitted(payload, field) else {
            return Ok(());
        };
        if field.encrypted() != secret_event {
            return Err(Error::Invalid);
        }
        // Keep non-secret drafts when the live transport resets an answered
        // form. Never retain or render a secret submission after refusal.
        self.draft = (!secret_event).then(|| submitted.clone());
        let outcome = if secret_event {
            reveal::save_secret(
                db,
                reveal::SecretContext {
                    boundary: &self.core.boundary,
                    settings: &self.core.settings,
                    parties: &self.core.parties,
                    step_up: &self.core.step_up,
                    operator: self.operator,
                    company: self.picked.company(),
                },
                scope,
                self.target(),
                self.picked.audit_name(),
                field,
                &submitted,
            )
            .await
        } else {
            let clear = match form::decide(field, &submitted) {
                Ok(Step::Skip) => {
                    self.flash(StatusKind::Info, form::saved_message(0, 0));
                    return Ok(());
                }
                Ok(step) => matches!(step, Step::Clear),
                Err(message) => {
                    self.flash(
                        StatusKind::Error,
                        format!("{}: {message}", field.editor.label),
                    );
                    return Ok(());
                }
            };
            let (contract, input) = self.setting_call(field, clear, &submitted);
            self.submit_contract(db, scope, credential, "save_settings", contract, input)
                .await
                .map(|_| if clear { (0, 1) } else { (1, 0) })
        };
        match outcome {
            Ok((written, cleared)) => {
                let kind = if written + cleared == 0 {
                    StatusKind::Info
                } else {
                    StatusKind::Success
                };
                self.flash(kind, form::saved_message(written, cleared));
                Ok(())
            }
            Err(error @ (Error::StepUpRequired { .. } | Error::Unauthorized)) => Err(error),
            Err(error) => self.refused(db, scope, error, Some(field)).await,
        }
    }

    async fn restore(&mut self, db: &mut Db, scope: &Scope, credential: &str) -> Result<()> {
        if !self.writable(db, scope).await? {
            self.pending_restore = None;
            return Ok(());
        }
        let Some(held) = self.pending_restore.take() else {
            return Ok(());
        };
        let outcome = if self.operator {
            let input = operator_agent::scope_input(self.target(), json!({ "keys": held }));
            self.submit_contract(
                db,
                scope,
                credential,
                "restore_defaults",
                SETTINGS_RESTORE,
                input,
            )
            .await
            .map(|reply| reply["result"]["restored"].as_u64().unwrap_or(0) as usize)
        } else {
            self.restore_delegated(db, scope, credential, &held).await
        };
        match outcome {
            Ok(count) => {
                let kind = if count == 0 {
                    StatusKind::Info
                } else {
                    StatusKind::Success
                };
                let kept = if matches!(self.picked, Picked::Global) {
                    let plan = self.plan(db, scope).await?;
                    let target = self.target();
                    plan.fields
                        .iter()
                        .filter(|field| field.overridden && !field.restorable(target))
                        .count()
                } else {
                    0
                };
                self.flash(kind, form::restored_message(count, kept));
                Ok(())
            }
            Err(error @ (Error::StepUpRequired { .. } | Error::Unauthorized)) => {
                self.pending_restore = Some(held);
                Err(error)
            }
            Err(error) => self.refused(db, scope, error, None).await,
        }
    }

    /// Delegated staff restore through the company contract atomically in one
    /// transaction: asked now, so a save since the dialog opened or a revoked
    /// field is skipped rather than reported.
    async fn restore_delegated(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        held: &[String],
    ) -> Result<usize> {
        let plan = self.plan(db, scope).await?;
        let target = self.target();
        let inputs: Vec<Value> = plan
            .fields
            .iter()
            .filter(|field| field.restorable(target) && held.iter().any(|key| key == field.key))
            .map(|field| self.setting_call(field, true, "").1)
            .collect();
        if inputs.is_empty() {
            return Ok(0);
        }
        let count = inputs.len();
        let call = Call {
            scope,
            credential,
            service: PAGES,
            event: "restore_defaults",
            contract: COMPANY_RESTORE,
        };
        let reply = self
            .core
            .contracts
            .submit_many(db, &call, inputs)
            .await
            .map_err(operator_agent::map_page_error)?;
        Ok(reply["results"]
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter(|row| row["result"]["result"]["will_change"] == true)
                    .count()
            })
            .unwrap_or(count))
    }

    /// A step-up refusal stays on the form. Every other error propagates.
    fn note_step_up(
        &mut self,
        error: Error,
        where_: &'static str,
        field_posted: bool,
    ) -> Result<()> {
        match error {
            Error::StepUpRequired { reason, .. } => {
                self.step_up_where = where_;
                self.step_up_error =
                    bilibi_step_up::inline_refusal(reason, field_posted).to_owned();
                Ok(())
            }
            other => Err(other),
        }
    }

    /// A refused or failed write is a flash, never a page-clearing error; only
    /// a lost session propagates.
    async fn refused(
        &mut self,
        db: &Db,
        scope: &Scope,
        error: Error,
        field: Option<&form::Field>,
    ) -> Result<()> {
        let label = field.map(|field| field.editor.label);
        let message = match error {
            Error::Unauthorized => return Err(Error::Unauthorized),
            Error::StepUpRequired { .. } => return Err(error),
            Error::Forbidden if self.picked.company().is_some() => COMPANY_ARCHIVED.to_owned(),
            Error::Forbidden => PLATFORM_DENIED.to_owned(),
            Error::NotFound if self.picked.company().is_some() => {
                self.fallback_missing_company(db, scope).await?;
                COMPANY_GONE.to_owned()
            }
            Error::Refused(message) => match label {
                Some(label) => format!("{label}: {message}"),
                None => message,
            },
            // A value its own definition accepts is refused by a rule over
            // related settings: say which.
            Error::Invalid => match (label, field) {
                (Some(label), Some(field)) => {
                    match self.core.settings.constraint_messages(field.key).first() {
                        Some(rule) => format!("{label}: {rule} Nothing was changed."),
                        None => format!("{label}: the value was refused; nothing was changed."),
                    }
                }
                _ => UNAVAILABLE.to_owned(),
            },
            _ => UNAVAILABLE.to_owned(),
        };
        self.flash(StatusKind::Error, message);
        Ok(())
    }

    /// Shows one stored secret after Base Step-up.
    async fn reveal(&mut self, db: &Db, scope: &Scope, plan: &Plan, key: &str) -> Result<()> {
        let client = db.get().await?;
        let reveal = Reveal {
            settings: &self.core.settings,
            step_up: &self.core.step_up,
            operator: self.operator,
            target: self.target(),
        };
        match reveal.reveal(&**client, plan, scope, key).await {
            Ok(value) => {
                let duration = plan
                    .field(key)
                    .map_or(10_000, |field| field.editor.reveal_duration_ms);
                self.flash = None;
                self.editing = Some(key.into());
                self.row_status = CommitStatus::None;
                self.events.push((
                    "secret:reveal",
                    json!({"id": format!("input-{}", form::dom(key)), "value": value, "duration_ms": duration}),
                ));
            }
            Err(Refusal::StepUp(error)) => {
                self.editing = Some(key.into());
                return Err(error);
            }
            Err(Refusal::AuditUnavailable) => self.flash(
                StatusKind::Error,
                "The reveal could not be recorded, so the value was not shown. Try again later.",
            ),
            Err(Refusal::Refused) => {
                self.flash(StatusKind::Error, "This stored value cannot be shown.");
            }
        }
        Ok(())
    }

    async fn render(&mut self, db: &Db, scope: &Scope) -> Result<String> {
        let plan = self.plan(db, scope).await?;
        self.list
            .filters
            .insert("company".into(), self.picked.value());
        let client = db.get().await?;
        let can_reveal = reveal::available(
            &**client,
            &plan,
            &self.core.settings,
            scope,
            self.operator,
            self.target(),
        )
        .await?;
        let keyed = self.core.settings.encryption_available();
        // Below Global, restoring clears overrides so the values inherit.
        let inherits = !matches!(self.picked, Picked::Global);
        let enrolled = self.core.step_up.enrolled(scope).await?;
        let mut protected_override = false;
        let mut rows = Vec::new();
        let wanted = self.list.search.trim().to_lowercase();
        let mut fields: Vec<_> = plan
            .fields
            .iter()
            .filter(|field| {
                let area = &self.list.filters["area"];
                let module = &self.list.filters["module"];
                let keys = &self.list.filters["keys"];
                let keyed = keys.split(',').any(|token| {
                    let token = token.trim();
                    if token.is_empty() {
                        false
                    } else if let Some(prefix) = token.strip_suffix('.') {
                        field.key.starts_with(token) || field.key == prefix
                    } else {
                        field.key == token
                    }
                });
                (area.is_empty() || field.editor.group == area)
                    && (module.is_empty() || field.module == module)
                    && (keys.is_empty() || keyed)
            })
            .filter(|field| {
                wanted.is_empty()
                    || [field.editor.label, field.key, field.editor.help]
                        .iter()
                        .any(|text| text.to_lowercase().contains(&wanted))
                    || (!field.encrypted()
                        && !self.core.images.contains_key(field.key)
                        && (form::input_value(field).to_lowercase().contains(&wanted)
                            || displayed(field, false).to_lowercase().contains(&wanted)))
            })
            .collect();
        let sort_key = self.list.sort_by.as_deref().unwrap_or("setting");
        let sort_value = |field: &Field| {
            match sort_key {
                "value" => displayed(field, self.core.images.contains_key(field.key)),
                "area" => field.editor.group.into(),
                "scope" => self.applies_to(field),
                _ => field.editor.label.into(),
            }
            .to_lowercase()
        };
        fields.sort_by(|left, right| {
            let order = sort_value(left)
                .cmp(&sort_value(right))
                .then_with(|| left.key.cmp(right.key));
            if self.list.sort_dir == Some(SortDir::Desc) {
                order.reverse()
            } else {
                order
            }
        });
        // Restore covers all visible settings, even while a search hides rows.
        let target = self.target();
        let mut kept = 0usize;
        let mut restore_keys = Vec::new();
        for field in &plan.fields {
            let restorable = field.restorable(target);
            if field.overridden && !restorable {
                kept += 1;
            }
            if !self.operator && field.encrypted() && restorable && !enrolled {
                protected_override = true;
            }
            if let Some(guard) = self.core.step_up.guarding_setting(field.key) {
                protected_override |= restorable
                    && !enrolled
                    && self
                        .core
                        .step_up
                        .required(scope, guard.operation.key)
                        .await?;
            }
            if self
                .pending_restore
                .as_ref()
                .is_some_and(|held| held.iter().any(|key| key == field.key))
            {
                restore_keys.extend(self.save_keys(field));
            }
        }
        restore_keys.sort_unstable();
        restore_keys.dedup();
        let restore_error = if self.step_up_where == "restore" {
            self.step_up_error.as_str()
        } else {
            ""
        };
        let restore_step_up = if self.pending_restore.is_some() {
            inline_block(
                &self.core.step_up,
                scope,
                "settings-restore-step-up",
                &restore_keys,
                "/system/settings",
                restore_error,
            )
            .await?
        } else {
            Html::EMPTY
        };
        let page = self.list.paginate(&fields);
        let counts = page.counts;
        let compact = self.columns.mode() == bilibi_ui::flex_table::RowMode::Compact;
        let save_error = if self.step_up_where == "save" {
            self.step_up_error.as_str()
        } else {
            ""
        };
        let reveal_error = if self.step_up_where == "reveal" {
            self.step_up_error.as_str()
        } else {
            ""
        };
        for field in page.entries {
            let editing = self.editing.as_deref() == Some(field.key);
            let (step_up, reveal_step_up) = if editing {
                let keys = self.save_keys(field);
                let step_up = inline_block(
                    &self.core.step_up,
                    scope,
                    "settings-step-up",
                    &keys,
                    "/system/settings",
                    save_error,
                )
                .await?;
                let reveal_step_up = if can_reveal && field.revealable() {
                    inline_block(
                        &self.core.step_up,
                        scope,
                        "settings-reveal-step-up",
                        &[reveal::STEP_UP],
                        "/system/settings",
                        reveal_error,
                    )
                    .await?
                } else {
                    Html::EMPTY
                };
                (step_up, reveal_step_up)
            } else {
                (Html::EMPTY, Html::EMPTY)
            };
            rows.push(
                build_row(
                    &**client,
                    &self.core,
                    scope,
                    &self.uploads,
                    RowArgs {
                        field,
                        is_global: !inherits,
                        editing,
                        compact,
                        image: self.core.images.get(field.key).copied(),
                        can_reveal,
                        keyed,
                        draft: if editing { self.draft.as_deref() } else { None },
                        row_status: &self.row_status,
                        applies_to: self.applies_to(field),
                        step_up,
                        reveal_step_up,
                    },
                )
                .await?,
            );
        }
        let mut table = FlexTable::new("settings-table", self.columns.flex_columns(), rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir)
            .pagination(Pagination::new(
                "settings-pagination",
                counts,
                &SPEC.page_sizes,
            ));
        self.columns.apply_to(&mut table);
        let empty = if plan.fields.is_empty() && !plan.withheld.is_empty() {
            EmptyState::forbidden(withheld_wording(&plan.withheld))
        } else if !wanted.is_empty()
            || !self.list.filters["area"].is_empty()
            || !self.list.filters["module"].is_empty()
        {
            EmptyState::missing(
                "No settings match your search or filters.",
                "Try another search or choose All areas and All modules.",
            )
        } else {
            EmptyState::missing("There are no settings to change here.", "")
        };
        table.empty = Some(bilibi_ui::TableEmpty::State(empty));
        let table = render(table)?;
        let header = render(Header {
            title: Html::text(TITLE),
            subtitle: "",
            ..Header::default()
        })?;
        let (options, scopes) = scope_options(
            &**client,
            &self.core,
            scope,
            &plan,
            self.operator,
            &self.picked,
            &self.company_query,
        )
        .await?;
        let unset_scope = if self.operator {
            GLOBAL
        } else {
            self.default_company.as_str()
        };
        let toolbar = render_toolbar(
            &self.list,
            &plan,
            &self.picked,
            unset_scope,
            &self.company_query,
            &options,
        )?;
        let dialog = restore_dialog(
            &self.picked,
            self.pending_restore.as_deref(),
            kept,
            restore_step_up,
            scope.csrf.as_str(),
        )?;
        let message = |kind| match &self.flash {
            Some((k, text)) if *k == kind => text.as_str(),
            _ => "",
        };
        let restore_setup = if protected_override && scope.impersonator().is_none() {
            self.core
                .step_up
                .prompt(scope, "/system/settings")
                .await
                .unwrap_or_default()
        } else {
            String::new()
        };
        let view = SettingsView {
            flash: FlashMap {
                error: message(StatusKind::Error),
                warning: message(StatusKind::Warning),
                success: message(StatusKind::Success),
                info: message(StatusKind::Info),
            },
            header,
            scopes,
            table,
            toolbar,
            restore: if protected_override {
                Html::render(&bilibi_ui::StepUpCode::setup(
                    "settings-restore-setup",
                    &restore_setup,
                ))
                .map_err(|_| Error::Internal)?
            } else {
                render(Button {
                    id: "settings-restore",
                    button_type: "button",
                    event: "request_restore",
                    body: Html::text(if inherits {
                        "Clear overrides"
                    } else {
                        "Restore Defaults"
                    }),
                    ..Button::default()
                })?
            },
            dialog,
        };
        view.render().map_err(|_| Error::Internal)
    }
}

impl Page<Scope, Error> for Pages {
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "global").then_some(TITLE)
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            if request.operation != "global" {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut editor = Editor::open(self.0.clone(), request.query, request.db, scope).await?;
            Ok(PageBody {
                html: editor.render(request.db, scope).await?,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if request.operation == "image" {
                return crate::image_panel::mount(self.0.clone(), &request).map(Some);
            }
            if request.operation != "global" {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let editor = Editor::open(self.0.clone(), request.query, request.db, scope).await?;
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(editor);
            Ok(Some(state))
        })
    }
}

impl LiveState<Scope, Error> for Editor {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let before = self.flash.clone();
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.step_up_error.clear();
                    self.step_up_where = "";
                    self.pending_restore = None;
                    let explicit = values.get("company").is_some_and(|v| !v.is_empty());
                    self.list = list(values)?;
                    if !self.operator && !explicit {
                        self.list
                            .filters
                            .insert("company".into(), self.default_company.clone());
                    }
                    self.apply_scope(request.db, request.scope).await?;
                }
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            let html = self.render(request.db, request.scope).await?;
            let notice = self.flash.clone().filter(|_| self.flash != before);
            Ok(LiveBody {
                html,
                query: self.list.to_params(),
                notice,
                events: std::mem::take(&mut self.events),
                ..LiveBody::default()
            })
        })
    }
    fn uploads(&mut self) -> Option<&mut Uploads> {
        Some(&mut self.uploads)
    }
}
