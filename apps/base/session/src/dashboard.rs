//! The Sessions dashboard widget (`session.dashboard-stats`): live open
//! session and distinct signed-in user counts, platform-wide.
use crate::{contributions::PATH, Sessions, LIST};
use askama::Template;
use bilibi_authz::effective_capabilities;
use bilibi_dashboard::{PanelArgs, PanelCache};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageRequest},
    StatItem, StatStrip,
};
use std::sync::Arc;
use tokio_postgres::GenericClient;

impl Sessions {
    /// How many active sessions and distinct signed-in accounts exist right
    /// now, platform-wide. For an impersonated session, the signed-in account
    /// is the impersonating operator.
    pub(crate) async fn active_summary(
        &self,
        client: &(impl GenericClient + Sync),
    ) -> Result<(i64, i64)> {
        let idle = self.policy(client).await?.idle_seconds as f64;
        let row = client
            .query_one(
                "SELECT count(*), count(DISTINCT (tenant_id, COALESCE(impersonator_id, user_id))) FROM sessions WHERE ended_reason IS NULL AND expires_at>now() AND last_activity>now()-make_interval(secs => $1::double precision)",
                &[&idle],
            )
            .await?;
        Ok((row.get(0), row.get(1)))
    }
}

/// The dashboard widget: how many active sessions and distinct signed-in
/// accounts exist right now. Counts are platform-wide, read again when the
/// dashboard counts a refresh and only while `admin.system.session.list` is
/// effective; otherwise em dashes and no query. Links to the list unless the
/// account is customizing the layout.
pub(crate) struct Panel {
    sessions: Arc<Sessions>,
    args: PanelArgs,
    cache: PanelCache,
}

impl Panel {
    pub(crate) fn new(sessions: Arc<Sessions>, request: &PageRequest<'_, Scope>) -> Result<Self> {
        Ok(Self {
            sessions,
            args: PanelArgs::from_request(request)?,
            cache: PanelCache::default(),
        })
    }
}

impl LiveState<Scope, Error> for Panel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            if !matches!(request.input, LiveInput::Refresh) {
                return Err(Error::Invalid);
            }
            if let Some(html) = self.cache.fresh(&self.args) {
                return Ok(LiveBody {
                    html: html.to_owned(),
                    ..LiveBody::default()
                });
            }
            let client = db.get().await?;
            let allowed = effective_capabilities(&**client, request.scope)
                .await?
                .contains(LIST);
            let (open, users) = if allowed {
                let (open, users) = self.sessions.active_summary(&**client).await?;
                (open.to_string(), users.to_string())
            } else {
                ("—".into(), "—".into())
            };
            let id = self.args.id();
            let html = StatStrip {
                id: &id,
                title: "Sessions",
                href: if allowed && !self.args.editing {
                    PATH
                } else {
                    ""
                },
                items: vec![
                    StatItem::number("Open", open),
                    StatItem::number("Signed-in users", users),
                ],
            }
            .render()
            .map_err(|_| Error::Internal)?;
            Ok(LiveBody {
                html: self.cache.store(html),
                ..LiveBody::default()
            })
        })
    }
}
