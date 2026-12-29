//! Staff live pages and record panels. The Knowledge module README documents their entry points.
mod article;
mod article_events;
mod article_sections;
mod categories_modal;
mod citation;
mod create_modal;
mod list;
mod panel;
mod tabs;
mod tabs_admin;
mod tags;

use crate::Knowledge;
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    ContractFileRef,
};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_module_registry::Services;
use bilibi_principal_directory::{PrincipalDirectory, PrincipalKind, PrincipalRef, Query};
use bilibi_records::Records;
use bilibi_tenancy::Scope;
use bilibi_ui::{page::*, status_badge, status_badges, BadgeKind, Html, UploadSpec, Uploads};
use jiff::{civil::Date, Timestamp};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

pub const SERVICE: &str = "core/knowledge.pages";
pub const INDEX: &str = "/knowledge";
pub const UPLOAD_FILES: &str = "files";
pub const MAX_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;

bilibi_table_columns::table_columns! { "core/knowledge",
    pub(crate) static REVISIONS = bilibi_table_columns::TableColumns::new("core_knowledge_revisions")
        .viewed_by(&[crate::VIEW])
        .references(&[("approver_id", "users")])
        .labels(&[
            ("for_support", "Support playbook"),
            ("useful_count", "Useful votes"),
            ("not_useful_count", "Not useful votes"),
            ("view_count", "Views"),
            ("review_due_on", "Review due"),
            ("verified_at", "Verified"),
            ("published_at", "Published"),
            ("publish_at", "Scheduled publish"),
            ("expires_at", "Expires"),
            ("publish_on_approve", "Publish on approval"),
        ])
        .shown(&[
            ("title", "title"),
            ("audience", "audience"),
            ("status", "status"),
            ("category_id", "category"),
            ("useful_count", "useful"),
        ])
        .exclude(&[
            ("body_markdown", "Read and edited on the article page"),
            ("deleted_at", "Removed revisions are not listed"),
        ]);
}

pub(crate) fn revision_path(article_id: i64, revision_id: i64) -> String {
    format!("{}?revision={revision_id}", article_path(article_id))
}

pub fn article_path(id: i64) -> String {
    format!("{INDEX}/articles/{id}")
}

fn active_link(rev: &crate::Revision, workspace: bool) -> Result<Html> {
    if rev.published_revision_id.is_some_and(|id| id != rev.id) {
        revision_link(rev.article_id, rev.id, &rev.title, workspace)
    } else {
        article_link(rev.article_id, &rev.title, workspace)
    }
}

pub(crate) fn article_link(id: i64, title: &str, workspace: bool) -> Result<Html> {
    record_link(id, title, workspace, &article_path(id))
}

pub(crate) fn revision_link(
    id: i64,
    revision_id: i64,
    title: &str,
    workspace: bool,
) -> Result<Html> {
    record_link(id, title, workspace, &revision_path(id, revision_id))
}

fn record_link(id: i64, title: &str, workspace: bool, href: &str) -> Result<Html> {
    render(bilibi_ui::lists::RecordLink {
        workspace,
        kind: crate::MODULE,
        record_id: &id.to_string(),
        href,
        class: "font-medium text-ink-strong hover:underline",
        body: Html::text(title),
    })
}

pub(crate) fn uploads() -> Uploads {
    Uploads::new([
        UploadSpec::resumable(UPLOAD_FILES, MAX_UPLOAD_BYTES).max_entries(crate::MAX_FILES)
    ])
}

pub(crate) fn audience_label(audience: &str) -> &'static str {
    match audience {
        "partner" => "Partner",
        "external" => "External",
        _ => "Internal",
    }
}

pub(crate) fn status_label(status: &str) -> &'static str {
    match status {
        "published" => "Published",
        "in_review" => "In review",
        "approved" => "Approved",
        "expired" => "Expired",
        _ => "Draft",
    }
}

pub(crate) fn status_badge_for(status: &str) -> Html {
    match status {
        "published" | "approved" => status_badge(BadgeKind::Success, status_label(status)),
        "in_review" => status_badge(BadgeKind::Warning, "In review"),
        "expired" => status_badge(BadgeKind::Danger, "Expired"),
        _ => status_badge(BadgeKind::Neutral, "Draft"),
    }
}

pub(crate) fn audience_badge_for(audience: &str, for_support: bool) -> Html {
    if for_support && audience != "external" {
        status_badges(&[
            (BadgeKind::Neutral, audience_label(audience)),
            (BadgeKind::Plain, "Support playbook"),
        ])
    } else {
        status_badge(BadgeKind::Neutral, audience_label(audience))
    }
}

#[derive(Clone)]
pub struct Pages {
    pub knowledge: Arc<Knowledge>,
    pub views: Arc<bilibi_grid::PageViews>,
    pub contracts: Arc<PageContracts>,
    pub records: Arc<Records>,
    pub directory: Arc<PrincipalDirectory>,
    pub display: Arc<bilibi_datetime::DisplayPolicy>,
    pub locales: Arc<bilibi_locale::Locales>,
}

impl Pages {
    pub fn new(s: &Services) -> bilibi_module_registry::Result<Self> {
        Ok(Self {
            knowledge: s.get(crate::SERVICE)?,
            views: s.get(bilibi_grid::PAGE_VIEWS)?,
            contracts: s.get(bilibi_agent_api::page::SERVICE)?,
            records: s.get(bilibi_records::SERVICE)?,
            directory: s.get("base/principal_directory.directory")?,
            display: s.get("base/datetime.display")?,
            locales: s.get("base/locale.locales")?,
        })
    }

    pub(crate) fn call<'a>(
        &self,
        scope: &'a Scope,
        credential: &'a str,
        event: &'a str,
        contract: &'static str,
    ) -> Call<'a> {
        Call {
            scope,
            credential,
            service: SERVICE,
            event,
            contract,
        }
    }

    pub(crate) async fn submit(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
        fallback: &str,
    ) -> Result<std::result::Result<Value, Refusal>> {
        let call = self.call(scope, credential, event, contract);
        match self.contracts.submit(db, &call, input).await {
            Ok(value) => Ok(Ok(value)),
            Err(err) => Ok(Err(refusal(err, fallback)?)),
        }
    }

    pub(crate) async fn submit_with_uploads(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
        uploads: &mut Uploads,
        fallback: &str,
    ) -> Result<std::result::Result<Value, Refusal>> {
        let call = self.call(scope, credential, event, contract);
        let outcome = {
            let ready = uploads.ready(UPLOAD_FILES);
            let refs: Vec<ContractFileRef<'_>> = ready.iter().copied().map(Into::into).collect();
            self.contracts
                .submit_with_files(db, &call, input, &refs)
                .await
        };
        match outcome {
            Ok(value) => {
                let _ = uploads.consume(UPLOAD_FILES);
                Ok(Ok(value))
            }
            Err(err) => Ok(Err(refusal(err, fallback)?)),
        }
    }

    pub(crate) async fn clock(&self, db: &Db, scope: &Scope) -> Result<Clock> {
        let client = db.get().await?;
        let locale = self.locales.resolve(&**client, scope, None).await?.locale;
        Ok(Clock(
            self.display.display(&**client, scope, None, locale).await?,
        ))
    }

    pub(crate) async fn user_names(
        &self,
        db: &Db,
        scope: &Scope,
        users: &[i64],
    ) -> Result<HashMap<i64, String>> {
        let principals: Vec<PrincipalRef> = users
            .iter()
            .filter_map(|id| PrincipalRef::new(PrincipalKind::User, *id).ok())
            .collect();
        if principals.is_empty() {
            return Ok(HashMap::new());
        }
        let client = db.get().await?;
        let ranked = self
            .directory
            .rank(&**client, scope, &principals, &Query::default())
            .await
            .map_err(|_| Error::Internal)?;
        Ok(principals
            .iter()
            .map(|p| (p.id(), ranked.label(*p)))
            .collect())
    }

    pub(crate) async fn capabilities(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> Result<(bool, bool, bool, bool)> {
        let client = db.get().await?;
        let can_author = bilibi_authz::holds_proof(&**client, scope, crate::AUTHOR).await?;
        let can_publish = bilibi_authz::holds_proof(&**client, scope, crate::PUBLISH).await?;
        let can_approve = bilibi_authz::holds_proof(&**client, scope, crate::APPROVE).await?;
        let can_manage = bilibi_authz::holds_proof(&**client, scope, crate::MANAGE).await?;
        Ok((can_author, can_publish, can_approve, can_manage))
    }
}

pub(crate) struct Clock(pub DisplayContext);

impl Clock {
    pub fn instant(&self, raw: &str) -> Option<bilibi_ui::flex_table::Instant> {
        let ts = raw.trim().parse::<Timestamp>().ok()?;
        let r = self.0.render(ts, Format::DateTime, Precision::Minute);
        Some(bilibi_ui::flex_table::Instant::new(
            &r.iso,
            &r.text,
            &r.company,
            &r.utc,
            r.mode.as_str(),
        ))
    }

    pub fn instant_cell(&self, raw: &str) -> bilibi_ui::flex_table::Cell {
        match self.instant(raw) {
            Some(inst) => bilibi_ui::flex_table::Cell::instant(inst),
            None => bilibi_ui::flex_table::Cell::text("—"),
        }
    }

    pub fn instant_html(&self, id: &str, raw: &str) -> Result<Html> {
        match self.instant(raw) {
            Some(inst) => render(bilibi_ui::flex_table::InstantView { id, instant: &inst }),
            None => Ok(Html::text("—")),
        }
    }

    pub fn date_text(&self, raw: &str) -> String {
        raw.trim()
            .parse::<Date>()
            .map_or_else(|_| "—".into(), |d| self.0.render_date(d))
    }
}

#[derive(Template)]
#[template(path = "knowledge_region.html")]
pub(crate) struct Region<'a> {
    pub id: &'a str,
    pub target: bool,
    pub body: Html,
}

#[derive(Template)]
#[template(path = "knowledge_detail.html")]
pub(crate) struct DetailShell<'a> {
    pub timezone_request: &'a str,
    pub id: &'a str,
    pub body: Html,
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% call ui::stack(parts=parts) %}{% endcall %}"#,
    ext = "html"
)]
pub(crate) struct Stack {
    pub parts: Vec<Html>,
}

pub(crate) fn render(template: impl Template) -> Result<Html> {
    Html::render(&template).map_err(|_| Error::Internal)
}

fn translation_review(value: &Value, article_id: i64) -> Result<Value> {
    let (source, translation) = value["key"]
        .as_str()
        .and_then(|key| key.split_once('/'))
        .ok_or(Error::Invalid)?;
    let (id, version) = parse_revision_key(source)?;
    let (translation_id, translation_version) = parse_revision_key(translation)?;
    Ok(
        serde_json::json!({"article_id": article_id, "revision_id": id, "version": version, "translation_revision_id":translation_id,"translation_version":translation_version}),
    )
}

fn event_revision(value: &Value) -> Result<(i64, i64)> {
    parse_revision_key(value["key"].as_str().ok_or(Error::Invalid)?)
}

fn parse_revision_key(key: &str) -> Result<(i64, i64)> {
    let (id, version) = key.split_once(':').ok_or(Error::Invalid)?;
    Ok((
        bilibi_ui::params::positive_id(Some(id)).ok_or(Error::Invalid)?,
        bilibi_ui::params::positive_id(Some(version)).ok_or(Error::Invalid)?,
    ))
}

pub(crate) fn event(value: &Value) -> Result<&str> {
    value
        .get("type")
        .and_then(Value::as_str)
        .ok_or(Error::Invalid)
}

pub(crate) enum Refusal {
    Fields(BTreeMap<String, Vec<String>>),
    Message(String),
}

impl Refusal {
    pub fn text(self) -> String {
        match self {
            Self::Message(msg) => msg,
            Self::Fields(fields) => fields.into_values().flatten().collect::<Vec<_>>().join(" "),
        }
    }
}

pub(crate) fn refusal(error: bilibi_agent_api::Error, fallback: &str) -> Result<Refusal> {
    use bilibi_agent_api::Error as E;
    Ok(match error {
        E::Backend(err @ (Error::Unauthorized | Error::StepUpRequired { .. })) => {
            return Err(err);
        }
        E::Forbidden | E::Backend(Error::Forbidden) => {
            Refusal::Message(bilibi_ui::forbidden("change knowledge articles"))
        }
        E::Backend(Error::Conflict | Error::Stale { .. }) | E::PlanRejected(_) => {
            Refusal::Message(bilibi_ui::stale_record().into())
        }
        E::NotFound => Refusal::Message("The article could not be found.".into()),
        E::InvalidInput(fields) => Refusal::Fields(fields),
        _ => Refusal::Message(fallback.into()),
    })
}

fn path_i64(request: &PageRequest<'_, Scope>, key: &str) -> Result<i64> {
    request
        .path
        .get(key)
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|n| *n > 0)
        .ok_or(Error::NotFound)
}

impl Page<Scope, Error> for Pages {
    fn keywords(&self, operation: &str) -> &'static [&'static str] {
        match operation {
            "list" => &[
                "knowledge",
                "guides",
                "policies",
                "faq",
                "handbook",
                "sop",
                "help",
            ],
            _ => &[],
        }
    }

    fn title(&self, operation: &str) -> Option<&'static str> {
        match operation {
            "list" => Some("Knowledge"),
            _ => None,
        }
    }

    fn render<'a>(&'a self, mut request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            let mut state = self.state(&mut request, scope).await?;
            let body = state
                .update(LiveRequest {
                    db: request.db,
                    scope,
                    credential: "",
                    input: LiveInput::Refresh,
                })
                .await?;
            let title = match request.operation {
                "article" => {
                    let article_id = path_i64(&request, "id")?;
                    let rev = if let Some(id) = article::selected_revision(&body.query)? {
                        let client = request.db.get().await?;
                        let fresh = self.knowledge.fresh(&**client, scope, crate::VIEW).await?;
                        let rev = crate::store::revision(&**client, &fresh, id).await?;
                        if rev.article_id != article_id {
                            return Err(Error::NotFound);
                        }
                        rev
                    } else {
                        self.knowledge
                            .revision(request.db, scope, article_id, None)
                            .await?
                    };
                    Some(rev.title.clone())
                }
                "citation" => Some("Citation".into()),
                _ => None,
            };
            Ok(PageBody {
                html: body.html,
                live: true,
                title,
            })
        })
    }

    fn mount<'a>(&'a self, mut request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            Ok(Some(self.state(&mut request, scope).await?))
        })
    }
}

impl Pages {
    async fn state(
        &self,
        request: &mut PageRequest<'_, Scope>,
        scope: &Scope,
    ) -> Result<Box<dyn LiveState<Scope, Error>>> {
        Ok(match request.operation {
            "list" => Box::new(
                list::KnowledgeIndex::new(
                    request.db,
                    self.clone(),
                    scope,
                    request.query,
                    request.framed,
                )
                .await?,
            ),
            "article" => Box::new(
                article::ArticlePage::new(
                    request.db,
                    self.clone(),
                    scope,
                    path_i64(request, "id")?,
                    request.query,
                    request.framed,
                )
                .await?,
            ),
            "citation" => Box::new(
                citation::CitationPage::new(request.db, self.clone(), scope, request).await?,
            ),
            "company_panel" | "person_panel" | "record_panel" => Box::new(
                panel::RecordKnowledgePanel::new(request.db, self.clone(), scope, request).await?,
            ),
            _ => return Err(Error::NotFound),
        })
    }
}
