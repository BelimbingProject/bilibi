use super::Reviews;
use bilibi_database::{Background, Notice, Notifications};
use std::sync::Arc;

impl Reviews {
    /// One listener per host, including changes made by another process.
    /// The payload is only a wake. Readers still authorise every lookup.
    pub(crate) fn listen(self: &Arc<Self>, background: &Background, source: Arc<Notifications>) {
        let reviews = Arc::downgrade(self);
        background.spawn(
            "refreshing cancelled and erased reviews",
            move |_| async move {
                while reviews.strong_count() > 0 {
                    if let Ok(mut notices) = source.subscribe("bilibi_review_removed").await {
                        drop(source);
                        while let Some(notice) = notices.next().await {
                            let Some(reviews) = reviews.upgrade() else {
                                return;
                            };
                            if let Notice::Payload(payload) = notice {
                                if let Ok((tenant, user, id)) =
                                    serde_json::from_str::<(i64, i64, String)>(&payload)
                                {
                                    reviews.wake_page(tenant, user);
                                    let _ = reviews.changed.send(id);
                                }
                            }
                        }
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
            },
        );
    }

    /// End pending reviews across all working memberships of the grants
    /// the caller just disabled or revoked under lock in this transaction.
    pub async fn end_connections_in(
        sql: &tokio_postgres::Transaction<'_>,
        connections: &[i64],
        reason: &str,
    ) -> bilibi_database::Result<()> {
        sql.execute(
            "SELECT base_agent_api_end_reviews($1,$2)",
            &[&connections, &reason],
        )
        .await?;
        Ok(())
    }
}
