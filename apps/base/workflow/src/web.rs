//! Browser adapter for the disposable Workflow reference page.
//! See the module README, “Reference page and owner integration”.
use crate::{
    history::Fact,
    pending::{PendingEntry, PendingQuery},
    ActionRequest, AvailableAction, Engine,
};
use askama::Template;
use bilibi_agent_api::page::{Call, PageContracts};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, DisplayPolicy};
use bilibi_grid::KeptColumns;
use bilibi_locale::Locales;
use bilibi_principal_directory::{PrincipalDirectory, PrincipalKind, PrincipalRef, Query};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    history::History,
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest,
    },
    BuiltinColumn, ColumnsOutcome, EmptyState, FlashMap, FlexRow, FlexTable, Html, ListColumns,
    StatusKind, TableEmpty,
};
use hmac::{Hmac, KeyInit, Mac};
use serde_json::Value;
use sha2::Sha256;
use std::{collections::HashMap, sync::Arc};

bilibi_table_columns::table_columns! { "base/workflow",
    static WORK = bilibi_table_columns::TableColumns::new("base_workflow_process_work_items")
        .labels(&[
            ("available_at", "Can start from"),
            ("delay_seconds", "Waits (seconds)"),
            ("dependency_mode", "Needs earlier steps"),
            ("executor_key", "Done by"),
            ("heartbeat_at", "Last sign of life"),
            ("input_ref", "Input"),
            ("lease_expires_at", "Held until"),
            ("max_attempts", "Most tries"),
            ("result_ref", "Result"),
            ("step_key", "Step"),
        ])
        .exclude(&[("run_id", "An internal key of the program")]);
}

/// The route capability. Declared in the vocabulary; no system role holds it.
pub const APPROVE: &str = "admin.reference.record.approve";
/// The bounded, non-business subject the reference adapters own.
pub const SUBJECT: &str = "reference.record";
const WORK_LIST: &str = "workflow-reference-work-rows";
const HISTORY_LIMIT: i64 = 500;
const WORK_LIMIT: i64 = 50;

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub struct Pages {
    /// Where each account's arrangement of a list is kept.
    pub views: std::sync::Arc<bilibi_grid::PageViews>,
    pub engine: Arc<Engine>,
    pub contracts: Arc<PageContracts>,
    pub display: Arc<DisplayPolicy>,
    pub locales: Arc<Locales>,
    pub directory: Arc<PrincipalDirectory>,
}

/// One sentence per refusal the person can act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    MissingCapability,
    StaleAction,
    SubjectNotFound,
    InvalidSubject,
    Changed,
    Other,
}
impl Failure {
    fn copy(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::MissingCapability => bilibi_ui::forbidden("do that").into(),
            Self::StaleAction => "That action is no longer available. Refresh the page.".into(),
            Self::SubjectNotFound => "This record is not available.".into(),
            Self::InvalidSubject => "This record address is not valid.".into(),
            Self::Changed => bilibi_ui::stale_record().into(),
            Self::Other => {
                "Workflow could not complete the request. Refresh the page and review the record."
                    .into()
            }
        }
    }
    fn on_load(error: &Error) -> Self {
        match error {
            Error::NotFound => Self::SubjectNotFound,
            Error::Forbidden => Self::MissingCapability,
            _ => Self::Other,
        }
    }
    fn on_execute(error: &Error) -> Self {
        match error {
            Error::Forbidden => Self::MissingCapability,
            error if error.is_conflict() => Self::Changed,
            Error::NotFound => Self::SubjectNotFound,
            _ => Self::Other,
        }
    }
}

/// One offered action with the idempotency key this rendering echoes.
#[derive(Clone, Debug)]
struct Offered {
    entry: AvailableAction,
    idempotency_key: String,
}
impl Offered {
    fn new(entry: AvailableAction, scope: &Scope, id: i64, version: i64) -> Result<Self> {
        let request = ActionRequest::new(
            &entry.key,
            format!("reference:{}", uuid::Uuid::new_v4()),
            version,
        )
        .for_entry(&entry);
        let idempotency_key = format!(
            "{}:{}:{}:{}:{}",
            request.idempotency_key,
            version,
            request.process_run_id.unwrap_or(0),
            request.expected_work_version.unwrap_or(0),
            offer_tag(scope, id, &request)?,
        );
        Ok(Self {
            entry,
            idempotency_key,
        })
    }
}

fn offer_tag(scope: &Scope, id: i64, request: &ActionRequest) -> Result<String> {
    let secret = scope
        .browser_session_fingerprint()
        .ok_or(Error::Unauthorized)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).map_err(|_| Error::Internal)?;
    let message = serde_json::to_vec(&(
        "workflow.reference.offer",
        scope.tenant(),
        scope.user(),
        id,
        request,
    ))
    .map_err(|_| Error::Internal)?;
    mac.update(&message);
    Ok(mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn offered_request(scope: &Scope, id: i64, event: &Value) -> Option<ActionRequest> {
    let token = event["idempotency_key"]
        .as_str()
        .filter(|token| token.len() <= 180)?;
    let [prefix, nonce, version, run, work_version, tag] = token.split(':').collect::<Vec<_>>()[..]
    else {
        return None;
    };
    if prefix != "reference" || uuid::Uuid::parse_str(nonce).is_err() {
        return None;
    }
    let mut request = ActionRequest::new(
        event["action"].as_str()?,
        format!("reference:{nonce}"),
        version.parse().ok()?,
    );
    request.process_run_id = positive(run);
    request.work_item_id = value(event, "work_item_id").and_then(|id| positive(&id));
    request.expected_work_version = positive(work_version);
    let expected = offer_tag(scope, id, &request).ok()?;
    crate::intent::same(&expected, tag).then_some(request)
}

/// A cell for the page's own fragments of the built-in columns.
#[derive(Template)]
#[template(source = r#"<span class="truncate">{{ text }}</span>"#, ext = "html")]
struct TextCell<'a> {
    text: &'a str,
}

/// The whole page.
#[derive(Template)]
#[template(path = "reference.html")]
struct View<'a> {
    flash: FlashMap<'a>,
    failure: Option<std::borrow::Cow<'static, str>>,
    actions: &'a [Offered],
    no_actions: EmptyState,
    work_count: usize,
    work_table: Html,
    history: Html,
}

pub struct State {
    pages: Pages,
    /// `None` when the address was not a positive integer.
    id: Option<i64>,
    actions: Vec<Offered>,
    history: Vec<Fact>,
    work: Vec<PendingEntry>,
    failure: Option<Failure>,
    flash: Option<(StatusKind, String)>,
    work_columns: KeptColumns,
}

fn columns(id: &str, builtins: Vec<BuiltinColumn>) -> Result<ListColumns> {
    // columns: WORK
    ListColumns::mount(id, builtins).map_err(|_| Error::Internal)
}
fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}
/// The event payload's values as strings, the shape every op is read in.
fn value(event: &Value, key: &str) -> Option<String> {
    match event.get(key)? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}
fn positive(text: &str) -> Option<i64> {
    text.parse::<i64>().ok().filter(|id| *id > 0)
}

impl State {
    fn new(pages: &Pages, path: &HashMap<String, String>) -> Result<Self> {
        let views = pages.views.clone();
        Ok(Self {
            pages: pages.clone(),
            id: path.get("id").and_then(|id| positive(id)),
            actions: vec![],
            history: vec![],
            work: vec![],
            failure: None,
            flash: None,
            work_columns: KeptColumns::later(
                views.clone(),
                "base-workflow-work",
                columns(
                    WORK_LIST,
                    vec![
                        BuiltinColumn::new("label", "Work"),
                        BuiltinColumn::new("status", "Status"),
                    ],
                )?,
                &Default::default(),
            ),
        })
    }

    /// Reads the record through the engine; every refusal becomes the page's
    /// failure copy rather than a page-clearing error.
    async fn load(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        let Some(id) = self.id else {
            return self.empty(Failure::InvalidSubject);
        };
        let engine = &self.pages.engine;
        let loaded = async {
            let available = engine.available_actions(db, scope, SUBJECT, id).await?;
            let history = engine
                .history(db, scope, SUBJECT, id, None, HISTORY_LIMIT)
                .await?;
            let work = engine
                .pending_work(
                    db,
                    scope,
                    &PendingQuery::new(WORK_LIMIT).subject(SUBJECT, id),
                )
                .await?;
            Ok::<_, Error>((
                crate::reference_contract::reference_actions(available),
                history.entries,
                work.entries,
            ))
        }
        .await;
        match loaded {
            Ok((available, history, work)) => {
                self.actions = available
                    .actions
                    .into_iter()
                    .map(|entry| Offered::new(entry, scope, id, available.subject_version))
                    .collect::<Result<_>>()?;
                self.history = history;
                self.work = work;
                self.failure = None;
                self.reload_columns();
                Ok(())
            }
            Err(Error::Unauthorized) => Err(Error::Unauthorized),
            Err(error) => self.empty(Failure::on_load(&error)),
        }
    }
    fn empty(&mut self, failure: Failure) -> Result<()> {
        self.failure = Some(failure);
        self.actions.clear();
        self.history.clear();
        self.work.clear();
        self.reload_columns();
        Ok(())
    }
    fn reload_columns(&mut self) {
        self.work_columns
            .load(&self.work, |e| e.item.id.to_string());
    }

    async fn execute(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &Value,
    ) -> Result<()> {
        let Some((id, request)) = self
            .id
            .and_then(|id| offered_request(scope, id, event).map(|request| (id, request)))
        else {
            self.failure = Some(Failure::StaleAction);
            return Ok(());
        };
        let input = serde_json::json!({"id": id, "request": {
            "action_key": request.action_key, "idempotency_key": request.idempotency_key,
            "expected_subject_version": request.expected_subject_version,
            "process_run_id": request.process_run_id, "work_item_id": request.work_item_id,
            "expected_work_version": request.expected_work_version
        }});
        let call = Call {
            scope,
            credential,
            service: "base/workflow.pages",
            event: "execute",
            contract: crate::reference_contract::EXECUTE,
        };
        match self.pages.contracts.submit(db, &call, input).await {
            Ok(_) => {
                self.flash = Some((StatusKind::Success, "Action completed.".into()));
                self.load(db, scope).await
            }
            Err(bilibi_agent_api::Error::Backend(Error::Unauthorized)) => Err(Error::Unauthorized),
            Err(bilibi_agent_api::Error::Backend(error)) => {
                self.failure = Some(Failure::on_execute(&error));
                Ok(())
            }
            Err(_) => {
                self.failure = Some(Failure::Other);
                Ok(())
            }
        }
    }

    async fn grid(db: &mut Db, scope: &Scope, columns: &mut KeptColumns, event: &Value) {
        let params: HashMap<String, String> = event
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(key, _)| Some((key.clone(), value(event, key)?)))
            .collect();
        // Built-in columns here carry no sort key, so Sort never arrives;
        // Update and Noop both re-render what the arrangement now shows.
        let _ = matches!(
            columns.handle(db, scope, &params).await,
            ColumnsOutcome::Update
        );
    }

    async fn display(&self, db: &Db, scope: &Scope) -> Result<DisplayContext> {
        let client = db.get().await?;
        let locale = self
            .pages
            .locales
            .resolve(&**client, scope, None)
            .await?
            .locale;
        self.pages
            .display
            .display(&**client, scope, None, locale)
            .await
    }

    async fn body(&mut self, db: &mut Db, scope: &Scope) -> Result<String> {
        self.work_columns.ready(db, scope).await?;
        let ids = self.work.iter().map(|entry| entry.item.id);
        WORK.load(db, scope, &mut self.work_columns, ids).await?;
        let display = self.display(db, scope).await?;
        let flash = match &self.flash {
            Some((StatusKind::Success, message)) => FlashMap {
                success: message,
                ..bilibi_ui::NO_FLASH
            },
            Some((StatusKind::Error, message)) => FlashMap {
                error: message,
                ..bilibi_ui::NO_FLASH
            },
            _ => bilibi_ui::NO_FLASH,
        };
        let view = View {
            flash,
            failure: self.failure.map(Failure::copy),
            actions: &self.actions,
            no_actions: EmptyState::missing(
                "No actions available",
                "Actions appear when your role and the current work allow them.",
            ),
            work_count: self.work.len(),
            work_table: self.work_table()?,
            history: self.history_view(db, scope, &display).await?,
        };
        view.render().map_err(|_| Error::Internal)
    }

    fn work_table(&self) -> Result<Html> {
        let mut rows = Vec::new();
        for entry in &self.work {
            let mut row = FlexRow::new(entry.item.id.to_string());
            row.dom_id = Some(format!("workflow-work-{}", entry.item.id));
            row = row
                .slot(
                    "label",
                    render(TextCell {
                        text: &entry.item.label,
                    })?,
                )
                .slot(
                    "status",
                    render(TextCell {
                        text: &entry.item.status,
                    })?,
                );
            rows.push(row);
        }
        let mut table = FlexTable::new(WORK_LIST, self.work_columns.flex_columns(), rows);
        table.event = "work_grid";
        self.work_columns.apply_to(&mut table);
        table.caption = "Pending work";
        table.empty = Some(TableEmpty::State(EmptyState::missing(
            "No pending work",
            "",
        )));
        render(table)
    }

    async fn history_view(&self, db: &Db, scope: &Scope, display: &DisplayContext) -> Result<Html> {
        let user = |kind: &str, id: &str| {
            (kind == "user")
                .then(|| id.parse::<i64>().ok())
                .flatten()
                .and_then(|id| PrincipalRef::new(PrincipalKind::User, id).ok())
        };
        let principal = |fact: &Fact| user(&fact.actor_type, &fact.actor_id);
        let operator = |fact: &Fact| {
            let by = fact.impersonator.as_ref()?;
            user(by["kind"].as_str()?, by["id"].as_str()?)
        };
        let ids: Vec<_> = self
            .history
            .iter()
            .flat_map(|fact| [principal(fact), operator(fact)])
            .flatten()
            .collect();
        let client = db.get().await?;
        let names = self
            .pages
            .directory
            .rank(&**client, scope, &ids, &Query::default())
            .await
            .map_err(|_| Error::Internal)?;
        let events = self
            .history
            .iter()
            .map(|fact| {
                let actor =
                    principal(fact).map_or_else(|| "System".into(), |user| names.label(user));
                fact.reference_event(actor, operator(fact).map(|user| names.label(user)))
            })
            .collect::<Result<Vec<_>>>()?;
        let changes = self
            .history
            .iter()
            .filter(|fact| fact.kind == "transition" && fact.from_status != fact.status)
            .count();
        History::new(
            "workflow-status-history",
            "Status history",
            events,
            &display.timezone,
            display.mode.as_str(),
        )
        .expandable_card("workflow-reference-history", "status change", changes)
        .map_err(|_| Error::Internal)
    }
}

impl Page<Scope, Error> for Pages {
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            if request.operation != "reference" {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut state = State::new(self, request.path)?;
            state.load(request.db, scope).await?;
            Ok(PageBody {
                html: state.body(request.db, scope).await?,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            if request.operation != "reference" {
                return Err(Error::NotFound);
            }
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut state = State::new(self, request.path)?;
            state.load(request.db, scope).await?;
            let state: Box<dyn LiveState<Scope, Error>> = Box::new(state);
            Ok(Some(state))
        })
    }
}

impl LiveState<Scope, Error> for State {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope;
            match request.input {
                LiveInput::Refresh | LiveInput::Params(_) => self.load(request.db, scope).await?,
                LiveInput::Event(event) => match value(event, "type").as_deref() {
                    Some("execute") => {
                        self.execute(request.db, scope, request.credential, event)
                            .await?
                    }
                    Some("clear_failure") => self.failure = None,
                    Some("clear-flash") => {
                        if self.flash.as_ref().is_some_and(|(kind, _)| {
                            value(event, "key").as_deref() == Some(kind.name())
                        }) {
                            self.flash = None;
                        }
                    }
                    Some("work_grid") => {
                        Self::grid(request.db, scope, &mut self.work_columns, event).await
                    }
                    _ => return Err(Error::Invalid),
                },
            }
            let html = self.body(request.db, scope).await?;
            Ok(LiveBody {
                html,
                ..LiveBody::default()
            })
        })
    }
}
