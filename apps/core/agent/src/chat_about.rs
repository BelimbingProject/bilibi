//! The record a chat message is about: it is named beside the message and above
//! the composer, and opens the person's earlier messages about that record.
//! Names and pages come from `base/records` with the reader's own permissions.
use crate::{
    chat::{message_page, ChatMessage, MESSAGES, THREAD_PAGE_SIZE},
    chat_web::CHAT_LIST_PATH,
    self_service, AgentAccess, OAuthError,
};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_records::{Reference, Resolved};
use bilibi_tenancy::Scope;
use bilibi_ui::{params, Html, RelatedRecord};
use std::collections::{BTreeSet, HashMap};
use tokio_postgres::{IsolationLevel, Transaction};

/// The person's own messages about `$2`/`$3` and every record merged into it.
const ABOUT: &str = "m.tenant_id=$1 AND m.user_id=$4 AND m.erased_at IS NULL \
     AND (m.tenant_id, m.about_kind, m.about_id) IN";

/// The records one page names, and what it says about the next message.
pub(crate) struct Records {
    named: HashMap<Reference, Resolved>,
    next: Option<Reference>,
    earlier: bool,
}

impl AgentAccess {
    /// Names `shown` and the record on the page beside the chat, and finds
    /// whether this person has written about that record before.
    pub(crate) async fn chat_records(
        &self,
        db: &mut Db,
        scope: &Scope,
        framed: bool,
        shown: impl IntoIterator<Item = Reference>,
    ) -> Result<Records> {
        let next = self.viewed_record(scope, framed);
        let references: Vec<Reference> = shown
            .into_iter()
            .chain(next.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if references.is_empty() {
            return Ok(Records {
                named: HashMap::new(),
                next: None,
                earlier: false,
            });
        }
        let client = db.get_mut_to_read().await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let named: HashMap<Reference, Resolved> = self
            .records
            .resolve_on(&tx, scope, &references)
            .await?
            .into_iter()
            .filter(|record| record.label.is_some())
            .map(|record| (record.reference.clone(), record))
            .collect();
        let next = next.filter(|record| named.contains_key(record));
        let earlier = match &next {
            Some(record) => self.wrote_about(&tx, scope, record).await?,
            None => false,
        };
        tx.commit().await?;
        Ok(Records {
            named,
            next,
            earlier,
        })
    }

    async fn wrote_about(
        &self,
        tx: &Transaction<'_>,
        scope: &Scope,
        record: &Reference,
    ) -> Result<bool> {
        let Some(matched) = self
            .records
            .matching(tx, scope, &record.kind, &record.id)
            .await?
        else {
            return Ok(false);
        };
        let (tenant, kind, id) = matched.parameters();
        Ok(tx
            .query_one(
                &format!(
                    "SELECT EXISTS (SELECT 1 FROM core_agent_chat_messages m WHERE {ABOUT} ({}))",
                    matched.sql()
                ),
                &[&tenant, &kind, &id, &scope.user()],
            )
            .await?
            .get(0))
    }

    /// One page of this person's messages about `record` and the replies to
    /// them, from all their conversations in the tenant. `None` when they
    /// cannot open the record.
    pub(crate) async fn messages_about(
        &self,
        db: &mut Db,
        scope: &Scope,
        record: &Reference,
        before_seq: Option<i64>,
    ) -> std::result::Result<Option<(Vec<ChatMessage>, bool)>, OAuthError> {
        self_service(scope)?;
        let client = db.get_mut_to_read().await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .start()
            .await?;
        let Some(matched) = self
            .records
            .matching(&tx, scope, &record.kind, &record.id)
            .await?
        else {
            return Ok(None);
        };
        let (tenant, kind, id) = matched.parameters();
        let rows = tx
            .query(
                &format!(
                    "{MESSAGES} WHERE {ABOUT} ({}) AND ($5::bigint IS NULL OR m.seq < $5) \
                     ORDER BY m.seq DESC LIMIT $6",
                    matched.sql()
                ),
                &[
                    &tenant,
                    &kind,
                    &id,
                    &scope.user(),
                    &before_seq,
                    &(THREAD_PAGE_SIZE + 1),
                ],
            )
            .await?;
        tx.commit().await?;
        Ok(Some(message_page(rows)))
    }
}

impl Records {
    /// The record's name and link, empty when this person cannot open it.
    pub(crate) fn pill(&self, record: &Reference, id: String, framed: bool) -> Result<Html> {
        self.related(record, id, framed)
            .map_or(Ok(Html::EMPTY), |pill| {
                Html::render(&pill).map_err(|_| Error::Internal)
            })
    }

    fn related(&self, record: &Reference, id: String, framed: bool) -> Option<RelatedRecord> {
        self.named.get(record).map(|record| record.pill(id, framed))
    }

    /// Whether the next message carries the page: yes, unless the record on it
    /// is the one the person left out.
    pub(crate) fn next_line(
        &self,
        left_out: Option<&Reference>,
        narrowed: Option<&Reference>,
        framed: bool,
    ) -> Result<Html> {
        let Some(record) = &self.next else {
            return Ok(Html::EMPTY);
        };
        let Some(pill) = self.related(record, "chat-next-record".into(), framed) else {
            return Ok(Html::EMPTY);
        };
        let label = self
            .named
            .get(record)
            .and_then(|named| named.label.clone())
            .unwrap_or_default();
        Html::render(&NextRecord {
            left_out: left_out == Some(record),
            pill: Html::render(&pill).map_err(|_| Error::Internal)?,
            label,
            earlier: (self.earlier && narrowed != Some(record)).then(|| path(Some(record), None)),
        })
        .map_err(|_| Error::Internal)
    }
}

#[derive(Template)]
#[template(
    source = r#"{%- import "components.html" as ui -%}
<div id="chat-next-about" class="mb-2 flex flex-wrap items-center gap-x-2 gap-y-1 text-sm text-ink-muted">
{%- if left_out -%}
{% call ui::button(id="chat-about-include", button_type="button", event="include_record") %}Include {{ label }}{% endcall %}
{%- else -%}
<span class="inline-flex min-w-0 items-center gap-1">About {{ pill }}{% call ui::icon_button(icon="close", label="Leave out {}"|format(label), id="chat-about-leave-out", context=bilibi_ui::IconContext::Inline, event="leave_out_record") %}{% endcall %}</span>
{%- endif -%}
{%- if let Some(href) = earlier -%}
{% call ui::action_link(id="chat-about-earlier", icon="", title="Messages about {}"|format(label), href=href) %}Messages about this{% endcall %}
{%- endif -%}
</div>"#,
    ext = "html"
)]
struct NextRecord {
    left_out: bool,
    pill: Html,
    label: String,
    earlier: Option<String>,
}

#[derive(Template)]
#[template(
    source = r#"{%- import "components.html" as ui -%}
<div id="chat-filter" class="mb-2 flex flex-wrap items-center gap-x-3 gap-y-1 text-sm text-ink-muted"><span class="inline-flex min-w-0 items-center gap-1">Messages about {{ pill }}</span>{% call ui::action_link(id="chat-filter-all", icon="", title="View all messages", href=href) %}All messages{% endcall %}</div>"#,
    ext = "html"
)]
struct FilterLine {
    pill: Html,
    href: &'static str,
}

/// Says which record the thread is narrowed to, with the way back.
pub(crate) fn filter_line(pill: Html) -> Result<Html> {
    Html::render(&FilterLine {
        pill,
        href: CHAT_LIST_PATH,
    })
    .map_err(|_| Error::Internal)
}

/// The record `/ai/chat?about=<kind>:<id>` narrows the thread to.
pub(crate) fn parse(query: &HashMap<String, String>) -> Option<Reference> {
    let (kind, id) = query.get("about")?.split_once(':')?;
    (!kind.is_empty() && !id.is_empty()).then(|| Reference::new(kind, id))
}

/// The thread's address query for this record and page of messages.
pub(crate) fn query(about: Option<&Reference>, before: Option<i64>) -> HashMap<String, String> {
    about
        .map(|record| ("about".into(), format!("{}:{}", record.kind, record.id)))
        .into_iter()
        .chain(before.map(|seq| ("before".into(), seq.to_string())))
        .collect()
}

fn path(about: Option<&Reference>, before: Option<i64>) -> String {
    params::address(CHAT_LIST_PATH, &query(about, before))
}
