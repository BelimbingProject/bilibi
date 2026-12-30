//! The one step editor (ADR 44): numbered step cards, read first, edited as a
//! working copy and saved to the draft the agent operations read. Every action
//! is a button, so it works the same with a mouse, a finger and a keyboard.
mod view;

use super::{
    catalogue::{ProcessOwner, StepKind},
    describe::{self, Names},
    document::{Document, DocumentStep, Join, Kinds, Problem},
    edit,
    operations::{DISCARD, PUBLISH_DRAFT, RESTORE, SAVE},
    step_form::{Place, Records, StepDraft, FORM},
    store::{Definition, DefinitionVersion},
    web::{render, when, Pages, Refusal, INDEX},
    AUDIT, MANAGE, PUBLISH,
};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_grid::KeptColumns;
use bilibi_step_up::InlinePrompt;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PanelSpec},
    params, Alert, BackLink, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card,
    ColumnsOutcome, ConfirmDialog, DestructiveConfirm, ErrorSummary, Fact, Facts, FlexRow,
    FlexTable, Form, Header, Html, IconButton, ListColumns, ListSpec, ListState, LivePanelAnchor,
    Modal, ModalWidth, Pagination, StatusKind, StepCard, StepList, StepUpCode, Tab, Tabs,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "base/workflow",
    static PUBLISHED = bilibi_table_columns::TableColumns::new("base_workflow_definition_versions")
        .key(&["definition_id", "version"])
        .labels(&[("schema_version", "Format version")])
        .references(&[("published_by", "users")])
        .shown(&[("published_at", "published")])
        .exclude(&[
            ("definition_id", "Every row is of the process this page shows"),
            ("document", "The whole process as data; the page draws it"),
        ]);
}

const HISTORY_EMBED: &str = "audit.record-history";
const HISTORY_PANEL: &str = "workflow-record-history";
const AUDIT_LIST: &str = "admin.audit.log.list";
const PAGE_SIZES: [u64; 3] = [25, 50, 100];

static VERSIONS: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        page_sizes: PAGE_SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        omit_defaults: true,
        ..ListSpec::default()
    }
    .shared()
    .expect("workflow version list spec")
});

enum Dialog {
    Closed,
    /// Choosing the kind of a new step.
    Add {
        after: Option<String>,
    },
    Step(Box<StepDraft>),
    Changes(Vec<String>),
    Publish(InlinePrompt),
    Discard,
    /// Leaving with unsaved changes for the address held.
    Leave(String),
    Restore(i32),
    Version(i32),
}

pub(crate) struct Editor {
    pages: Pages,
    id: i64,
    versions_tab: bool,
    definition: Option<Definition>,
    /// The draft being edited. `None` shows the published version.
    working: Option<Document>,
    /// The draft version `working` came from; a save names it.
    fence: i64,
    dirty: bool,
    /// The saved draft moved on while this page held unsaved changes.
    stale: bool,
    /// The person chose to leave for this workflow list address.
    leaving: Option<String>,
    held: BTreeSet<&'static str>,
    dialog: Dialog,
    problems: Vec<Problem>,
    announcement: String,
    step_up_error: String,
    list: ListState,
    columns: KeptColumns,
    notice: Option<(StatusKind, String)>,
}

/// The step an input path of a refused write names.
fn problems_of(fields: std::collections::BTreeMap<String, Vec<String>>) -> Vec<Problem> {
    fields
        .into_iter()
        .flat_map(|(path, messages)| {
            let step = path
                .split('.')
                .skip_while(|part| *part != "document")
                .nth(1)
                .map(str::to_owned);
            messages.into_iter().map(move |message| {
                let problem = Problem::new(message);
                match &step {
                    Some(step) => problem.step(step.clone()),
                    None => problem,
                }
            })
        })
        .collect()
}

impl Editor {
    pub fn new(
        pages: Pages,
        path: &HashMap<String, String>,
        query: &HashMap<String, String>,
    ) -> Result<Self> {
        let views = pages.views.clone();
        let id = path
            .get("id")
            .and_then(|id| id.parse().ok())
            .filter(|id| *id > 0)
            .ok_or(Error::NotFound)?;
        Ok(Self {
            pages,
            id,
            versions_tab: query.get("tab").is_some_and(|tab| tab == "versions"),
            definition: None,
            working: None,
            fence: 0,
            dirty: false,
            stale: false,
            leaving: None,
            held: BTreeSet::new(),
            dialog: Dialog::Closed,
            problems: Vec::new(),
            announcement: String::new(),
            step_up_error: String::new(),
            list: ListState::parse(query, VERSIONS.clone()).map_err(|_| Error::Internal)?,
            // columns: PUBLISHED
            columns: KeptColumns::later(
                views.clone(),
                "base-workflow-versions",
                ListColumns::mount(
                    "workflow-versions",
                    vec![
                        BuiltinColumn::new("version", "Version"),
                        BuiltinColumn::new("published", "Published"),
                    ],
                )
                .map_err(|_| Error::Internal)?,
                &Default::default(),
            ),
            notice: None,
        })
    }

    pub fn title(&self) -> Option<String> {
        self.definition.as_ref().map(|d| {
            d.described
                .as_ref()
                .map_or_else(|| d.key.clone(), |r| r.title.clone())
        })
    }

    fn may_manage(&self) -> bool {
        self.held.contains(MANAGE)
    }

    fn owner(&self) -> Option<ProcessOwner> {
        let subject = &self.definition.as_ref()?.subject;
        self.pages
            .engine
            .process_owner(subject)
            .ok()
            .map(|(_, owner)| owner)
    }

    fn kinds(&self) -> Kinds {
        self.definition
            .as_ref()
            .map(|d| self.pages.engine.step_kinds(&d.subject))
            .unwrap_or_default()
    }

    /// The document the page shows.
    fn shown(&self) -> Option<&Document> {
        self.working
            .as_ref()
            .or_else(|| self.definition.as_ref()?.published.as_ref().map(|(_, d)| d))
    }

    /// Whether the cards carry their buttons.
    fn editing(&self) -> bool {
        self.working.is_some() && self.may_manage() && self.owner().is_some()
    }

    /// Reads the definition again and brings the working copy up to date,
    /// without dropping unsaved changes.
    pub async fn load(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        self.held = self.pages.capabilities(db, scope).await?;
        let client = db.get_mut_to_read().await?;
        let sql = client.transaction().await?;
        let definition = match self.pages.engine.definition_in(&sql, scope, self.id).await {
            Ok(definition) => Some(definition),
            Err(Error::NotFound) => None,
            Err(error) => return Err(error),
        };
        sql.commit().await?;
        self.definition = definition;
        let Some(definition) = &self.definition else {
            self.working = None;
            return Ok(());
        };
        if !self.may_manage() {
            self.working = None;
            self.dirty = false;
        } else if !self.dirty {
            self.working = definition.draft.clone();
            self.fence = definition.draft_version;
            self.stale = false;
        } else if definition.draft_version != self.fence {
            self.stale = true;
        }
        Ok(())
    }

    fn refused(&mut self, refusal: Refusal) {
        match refusal {
            Refusal::Invalid(fields) => self.problems = problems_of(fields),
            Refusal::Stale => {
                self.stale = self.dirty;
                self.notice = Some((StatusKind::Error, bilibi_ui::stale_record().into()));
            }
            Refusal::Message(message) => self.notice = Some((StatusKind::Error, message.into())),
            Refusal::StepUp(reason) => {
                self.step_up_error = bilibi_step_up::inline_refusal(reason, true).into();
            }
        }
    }

    /// One write through its operation. `Ok(None)` shows why it was refused.
    async fn write(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        call: (&str, &'static str),
        input: Value,
    ) -> Result<Option<Value>> {
        match self
            .pages
            .submit(db, scope, credential, call, input)
            .await?
        {
            Ok(result) => Ok(Some(result)),
            Err(refusal) => {
                self.refused(refusal);
                Ok(None)
            }
        }
    }

    /// Saves `document` as the draft over the version `fence` names.
    async fn save(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        document: Document,
        fence: i64,
    ) -> Result<bool> {
        let input = json!({"definition_id": self.id, "draft_version": fence, "document": document});
        let Some(result) = self
            .write(db, scope, credential, (event, SAVE), input)
            .await?
        else {
            return Ok(false);
        };
        self.fence = result["draft_version"].as_i64().ok_or(Error::Internal)?;
        self.working = Some(document);
        self.dirty = false;
        self.stale = false;
        Ok(true)
    }

    async fn check(&self, db: &mut Db, scope: &Scope, document: &Document) -> Result<Vec<Problem>> {
        let client = db.get_mut_to_read().await?;
        let sql = client.transaction().await?;
        let problems = self
            .pages
            .engine
            .check_definition_in(&sql, scope, document)
            .await?;
        sql.commit().await?;
        Ok(problems)
    }

    async fn changes(&self, db: &mut Db, scope: &Scope) -> Result<Vec<String>> {
        let (Some(definition), Some(working)) = (&self.definition, &self.working) else {
            return Ok(Vec::new());
        };
        let empty = Document::new(definition.key.clone(), definition.subject.clone());
        let before = definition.published.as_ref().map_or(&empty, |(_, d)| d);
        let client = db.get_mut_to_read().await?;
        let sql = client.transaction().await?;
        let names = self
            .pages
            .engine
            .record_names_in(&sql, scope, &definition.subject, &[before, working])
            .await?;
        sql.commit().await?;
        Ok(describe::changes(before, working, &self.kinds(), &names))
    }

    /// Applies a card action to the working copy and says what happened.
    fn rearrange(&mut self, action: &str, key: &str) {
        let kinds = self.kinds();
        let Some(document) = &self.working else {
            return;
        };
        let Some(step) = document.step(key) else {
            return;
        };
        let label = step.label.clone();
        let next = match action {
            "remove" => edit::remove(document, &kinds, key),
            "move_up" => edit::shift(document, &kinds, key, true),
            _ => edit::shift(document, &kinds, key, false),
        };
        if *document == next {
            return;
        }
        self.announcement = match next.number(key) {
            Some(number) => format!("Moved {label} to step {number} of {}.", next.steps.len()),
            None => format!("Removed {label}. {} steps remain.", next.steps.len()),
        };
        self.working = Some(next);
        self.dirty = true;
        self.problems.clear();
    }

    async fn event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        let kind = get("type").ok_or(Error::Invalid)?;
        let key = get("key").unwrap_or_default().to_owned();
        let version = get("version").and_then(|v| v.parse::<i32>().ok());
        self.announcement.clear();
        // The list's own events also answer a reader who may only look.
        match kind {
            "page" => {
                self.list.put_page(get("page"));
                return Ok(());
            }
            "filters" => {
                self.list.apply_filters(
                    &params::form_values_checked(
                        value,
                        bilibi_ui::list_state::FILTERS_FORM,
                        params::FIELD_LIMIT,
                    )
                    .map_err(Error::refused)?,
                );
                return Ok(());
            }
            "grid" => {
                let posted = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if matches!(
                    self.columns.handle(db, scope, &posted).await,
                    ColumnsOutcome::Sort(_)
                ) {
                    return Err(Error::Invalid);
                }
                return Ok(());
            }
            "close" => {
                self.dialog = Dialog::Closed;
                self.step_up_error.clear();
                return Ok(());
            }
            "view_version" => {
                self.dialog = Dialog::Version(version.ok_or(Error::Invalid)?);
                return Ok(());
            }
            // Back with unsaved changes asks first; the changes live only on
            // this page, so leaving drops them. Leaving needs no permission and
            // works when the process is gone.
            "leave_open" => {
                let to = get("href")
                    .filter(|href| back_to_index(href))
                    .unwrap_or(INDEX)
                    .to_owned();
                // With the process gone or the permission withdrawn there is
                // no working copy left to lose.
                if self.dirty && self.working.is_some() {
                    self.dialog = Dialog::Leave(to);
                } else {
                    self.leaving = Some(to);
                }
                return Ok(());
            }
            "leave" => {
                let to = match std::mem::replace(&mut self.dialog, Dialog::Closed) {
                    Dialog::Leave(to) => to,
                    _ => INDEX.to_owned(),
                };
                self.leaving = Some(to);
                return Ok(());
            }
            _ => {}
        }
        let Some(definition) = self.definition.clone() else {
            return Ok(());
        };
        if !self.may_manage() {
            self.notice = Some((
                StatusKind::Error,
                bilibi_ui::forbidden("change this process"),
            ));
            return Ok(());
        }
        match kind {
            "edit" => {
                let document = definition
                    .draft
                    .clone()
                    .or_else(|| definition.published.as_ref().map(|(_, d)| d.clone()))
                    .unwrap_or_else(|| {
                        Document::new(definition.key.clone(), definition.subject.clone())
                    });
                self.problems.clear();
                self.save(
                    db,
                    scope,
                    credential,
                    "edit",
                    document,
                    definition.draft_version,
                )
                .await?;
                self.versions_tab = false;
            }
            "save" => {
                if let Some(document) = self.working.clone() {
                    self.problems.clear();
                    if self
                        .save(db, scope, credential, "save", document, self.fence)
                        .await?
                    {
                        self.notice = Some((StatusKind::Success, "Draft saved.".into()));
                    }
                }
            }
            "reload" => {
                self.dirty = false;
                self.stale = false;
                self.problems.clear();
                self.dialog = Dialog::Closed;
            }
            "validate" => {
                if let Some(document) = &self.working {
                    self.problems = self.check(db, scope, document).await?;
                    if self.problems.is_empty() {
                        self.notice = Some((StatusKind::Success, "No problems found.".into()));
                    }
                }
            }
            "changes" => self.dialog = Dialog::Changes(self.changes(db, scope).await?),
            "add_open" => {
                let after = get("after").filter(|a| !a.is_empty()).map(str::to_owned);
                self.dialog = Dialog::Add { after };
            }
            "add_kind" => {
                let (Dialog::Add { after }, Some(document)) = (&self.dialog, &self.working) else {
                    return Ok(());
                };
                let kinds = self.kinds();
                let chosen: &'static StepKind = kinds
                    .get(get("kind").unwrap_or_default())
                    .copied()
                    .filter(|k| self.held.contains(k.capability))
                    .ok_or(Error::Invalid)?;
                let draft = StepDraft::open(
                    document,
                    &kinds,
                    chosen,
                    Place::Add {
                        after: after.clone(),
                    },
                );
                self.dialog = Dialog::Step(Box::new(draft));
            }
            "edit_step" => {
                let Some(document) = &self.working else {
                    return Ok(());
                };
                let kinds = self.kinds();
                let chosen = document
                    .step(&key)
                    .and_then(|step| kinds.get(step.kind.as_str()).copied())
                    .filter(|k| self.held.contains(k.capability))
                    .ok_or(Error::Invalid)?;
                let draft = StepDraft::open(document, &kinds, chosen, Place::Edit { key });
                self.dialog = Dialog::Step(Box::new(draft));
            }
            "step_form" => {
                let posted = params::form_values_checked(value, FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let kinds = self.kinds();
                let max_steps = self.owner().ok_or(Error::Invalid)?.max_steps;
                let (Dialog::Step(draft), Some(document)) = (&mut self.dialog, &self.working)
                else {
                    return Ok(());
                };
                draft.posted(posted);
                if let Some(next) = draft.apply(document, &kinds, max_steps) {
                    if *document != next {
                        self.dirty = true;
                        self.problems.clear();
                    }
                    self.working = Some(next);
                    self.dialog = Dialog::Closed;
                }
            }
            "remove" | "move_up" | "move_down" => self.rearrange(kind, &key),
            "publish_open" => {
                let Some(document) = self.working.clone() else {
                    return Ok(());
                };
                self.problems.clear();
                if self.dirty
                    && !self
                        .save(
                            db,
                            scope,
                            credential,
                            "publish_open",
                            document.clone(),
                            self.fence,
                        )
                        .await?
                {
                    return Ok(());
                }
                self.problems = self.check(db, scope, &document).await?;
                if self.problems.is_empty() {
                    self.step_up_error.clear();
                    let back = format!("{INDEX}/{}", self.id);
                    self.dialog = Dialog::Publish(
                        self.pages
                            .engine
                            .publish_prompt(scope, &document, &back)
                            .await?,
                    );
                }
            }
            "publish" => {
                if !matches!(self.dialog, Dialog::Publish(_)) {
                    return Ok(());
                }
                let post = StepUpCode::posted(value);
                let proven = bilibi_step_up::present_inline(scope, post.code, post.method);
                self.step_up_error.clear();
                let input = json!({"definition_id": self.id, "draft_version": self.fence});
                match self
                    .pages
                    .submit(db, &proven, credential, ("publish", PUBLISH_DRAFT), input)
                    .await?
                {
                    Ok(result) => {
                        let version = result["published_version"].as_i64().unwrap_or_default();
                        self.notice = Some((
                            StatusKind::Success,
                            format!("Published as version {version}."),
                        ));
                        self.working = None;
                        self.dirty = false;
                        self.dialog = Dialog::Closed;
                    }
                    // 2FA is asked again in the same dialog, also when it is
                    // not set up yet and there is no sentence to add.
                    Err(refusal) => {
                        if !matches!(refusal, Refusal::StepUp(_)) {
                            self.dialog = Dialog::Closed;
                        }
                        self.refused(refusal);
                    }
                }
            }
            "discard_open" => self.dialog = Dialog::Discard,
            "discard" => {
                self.dialog = Dialog::Closed;
                let input = json!({"definition_id": self.id, "draft_version": self.fence});
                if self
                    .write(db, scope, credential, ("discard", DISCARD), input)
                    .await?
                    .is_some()
                {
                    self.working = None;
                    self.dirty = false;
                    self.problems.clear();
                    self.notice = Some((StatusKind::Success, "Draft discarded.".into()));
                }
            }
            "restore_open" => {
                self.dialog = Dialog::Restore(version.ok_or(Error::Invalid)?);
            }
            "restore" => {
                let Dialog::Restore(version) = self.dialog else {
                    return Ok(());
                };
                self.dialog = Dialog::Closed;
                let fence = if self.dirty {
                    self.fence
                } else {
                    definition.draft_version
                };
                let input =
                    json!({"definition_id": self.id, "draft_version": fence, "version": version});
                if self
                    .write(db, scope, credential, ("restore", RESTORE), input)
                    .await?
                    .is_some()
                {
                    self.dirty = false;
                    self.versions_tab = false;
                    self.problems.clear();
                    self.notice = Some((
                        StatusKind::Success,
                        format!("Version {version} copied to the draft. Publish it to use it."),
                    ));
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    fn query(&self) -> HashMap<String, String> {
        let mut query = self.list.to_params();
        if self.versions_tab {
            query.insert("tab".into(), "versions".into());
        }
        query
    }
}

impl LiveState<Scope, Error> for Editor {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.load(request.db, request.scope).await?;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(values) => {
                    self.versions_tab = values.get("tab").is_some_and(|tab| tab == "versions");
                    self.list =
                        ListState::parse(values, VERSIONS.clone()).map_err(|_| Error::Internal)?;
                }
                LiveInput::Event(value) => {
                    self.event(request.db, request.scope, request.credential, value)
                        .await?;
                    if let Some(to) = self.leaving.take() {
                        return Ok(LiveBody {
                            redirect: Some(to),
                            ..LiveBody::default()
                        });
                    }
                    // A write moved the draft or the versions on.
                    self.load(request.db, request.scope).await?;
                }
            }
            let html = self.render(request.db, request.scope).await?;
            Ok(LiveBody {
                html,
                query: self.query(),
                rows: 1,
                notice: self.notice.take(),
                ..LiveBody::default()
            })
        })
    }

    fn panels(&self) -> Vec<PanelSpec> {
        if self.definition.is_none() || !self.held.contains(AUDIT_LIST) {
            return Vec::new();
        }
        vec![PanelSpec {
            id: HISTORY_PANEL.into(),
            embed: HISTORY_EMBED.into(),
            path: HashMap::from([
                ("panel".into(), HISTORY_PANEL.into()),
                ("kinds".into(), AUDIT.into()),
                ("id".into(), self.id.to_string()),
            ]),
            query: HashMap::new(),
        }]
    }
}

/// Whether `href` is a local address of the workflow list, as Back carries
/// the list's search, sort and page.
fn back_to_index(href: &str) -> bool {
    href.starts_with('/')
        && !href.starts_with("//")
        && !href.contains('\\')
        && !href.chars().any(char::is_control)
        && href.split('?').next() == Some(INDEX)
}
