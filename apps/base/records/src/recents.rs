//! Records a person opened or changed. The host calls [`Records::remember_open`]
//! when a staff member loads or changes a record page. The write is navigation
//! state: one upsert, not a business change and not an audit action.
use super::records::{Records, Reference};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use tokio_postgres::GenericClient;

const KEEP: i64 = 20;
const SHOW: i64 = 20;
const MAX_ID: usize = 128;

impl Records {
    /// The record page `path` names, when its kind's page has exactly one
    /// `{id}` and the id is a single path segment.
    pub fn record_on_path(&self, path: &str) -> Option<(&'static str, String)> {
        let path = path.split('?').next().unwrap_or(path);
        let path = path.split('#').next().unwrap_or(path);
        let path = path.trim_end_matches('/');
        let mut found: Option<(&str, String, usize)> = None;
        for kind in self.kinds() {
            let Some(template) = kind.path else {
                continue;
            };
            if template.matches("{id}").count() != 1 {
                continue;
            }
            let Some((prefix, suffix)) = template.split_once("{id}") else {
                continue;
            };
            if prefix.is_empty() || !path.starts_with(prefix) || !path.ends_with(suffix) {
                continue;
            }
            let id = &path[prefix.len()..path.len() - suffix.len()];
            if id.is_empty() || id.len() > MAX_ID || id.contains('/') || id.contains('%') {
                continue;
            }
            let longer = found
                .as_ref()
                .is_none_or(|(_, _, length)| prefix.len() > *length);
            if longer {
                found = Some((kind.key, id.to_owned(), prefix.len()));
            }
        }
        found.map(|(kind, id, _)| (kind, id))
    }

    /// Remembers that `scope` opened the record at `path`. An unknown path is
    /// ignored. An impersonated session does not write. A repeat inside a
    /// minute does not move the row. Keeps the latest [`KEEP`] rows.
    pub async fn remember_open(
        &self,
        client: &impl GenericClient,
        scope: &Scope,
        path: &str,
    ) -> Result<()> {
        if scope.impersonator().is_some() {
            return Ok(());
        }
        let Some((kind, id)) = self.record_on_path(path) else {
            return Ok(());
        };
        let wrote = client
            .execute(
                "INSERT INTO record_recents (tenant_id, user_id, record_kind, record_id, opened_at)
                 VALUES ($1, $2, $3, $4, now())
                 ON CONFLICT (tenant_id, user_id, record_kind, record_id)
                 DO UPDATE SET opened_at = now()
                 WHERE record_recents.opened_at < now() - interval '1 minute'",
                &[&scope.tenant(), &scope.user(), &kind, &id],
            )
            .await
            .map_err(Error::from)?;
        if wrote == 0 {
            return Ok(());
        }
        client
            .execute(
                "DELETE FROM record_recents AS recent
                 WHERE recent.tenant_id = $1 AND recent.user_id = $2
                   AND (recent.record_kind, recent.record_id) NOT IN (
                       SELECT record_kind, record_id FROM record_recents
                       WHERE tenant_id = $1 AND user_id = $2
                       ORDER BY opened_at DESC
                       LIMIT $3
                   )",
                &[&scope.tenant(), &scope.user(), &KEEP],
            )
            .await
            .map_err(Error::from)?;
        Ok(())
    }

    /// The records this person opened most recently, newest first.
    pub async fn recently_opened(
        &self,
        client: &impl GenericClient,
        scope: &Scope,
    ) -> Result<Vec<Reference>> {
        let rows = client
            .query(
                "SELECT record_kind, record_id FROM record_recents
                 WHERE tenant_id = $1 AND user_id = $2
                 ORDER BY opened_at DESC
                 LIMIT $3",
                &[&scope.tenant(), &scope.user(), &SHOW],
            )
            .await
            .map_err(Error::from)?;
        Ok(rows
            .iter()
            .map(|row| Reference::new(row.get::<_, String>(0), row.get::<_, String>(1)))
            .collect())
    }
}
