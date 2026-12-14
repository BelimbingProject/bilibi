//! Automatic public client discovery, extending the client
//! registry. Registrations are pre-authentication lifecycle receipts, like
//! devices; they assert no tenant, person, permission or verified app identity.
use crate::{
    connect_log::{self, Trail, Who},
    AgentAccess, ClientRegistration, OAuthError, OAUTH_REQUESTS_PER_MINUTE, UNUSED_CLIENT_DAYS,
};
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_integration::{Call, Origin, Outgoing};
use serde_json::{json, Value};
use std::time::Duration;

impl AgentAccess {
    /// RFC 7591 public clients only. Never returns a secret or grants access.
    pub async fn register_client(
        &self,
        db: &Db,
        registration: &ClientRegistration,
    ) -> Result<Value, OAuthError> {
        let metadata = match registration.checked() {
            Ok(metadata) => metadata,
            Err((error, why)) => {
                let mut trail = Trail::default();
                let error = trail.refuse(error, format!("the registration {why}"));
                self.record_refused(db, connect_log::REGISTER, Who::Nobody, "", trail, &error)
                    .await;
                return Err(error);
            }
        };
        let client = db.get().await?;
        // An app may still hold its client ID for a live grant or for 30 days
        // after the last one ended, so keep those. Bound each cleanup batch; no
        // historical connections or audit evidence are removed.
        client.execute("DELETE FROM core_agent_oauth_clients WHERE client_id IN (SELECT r.client_id FROM core_agent_oauth_clients r WHERE last_used_at < now()-make_interval(days => $1) AND NOT EXISTS (SELECT 1 FROM core_agent_connections c WHERE c.client_id=r.client_id AND least(c.expires_at, coalesce(c.revoked_at, c.expires_at)) > now()-make_interval(days => $1)) ORDER BY last_used_at LIMIT 100)", &[&UNUSED_CLIENT_DAYS]).await?;
        let id = crate::secrets::secret()?;
        let issued: i64 = client.query_one("INSERT INTO core_agent_oauth_clients(client_id,metadata) VALUES($1,$2) RETURNING extract(epoch FROM created_at)::bigint", &[&id, &metadata]).await?.get(0);
        let name = metadata["client_name"].as_str().unwrap_or_default();
        self.record_step(db, connect_log::REGISTER, Who::Nobody, &id, name)
            .await?;
        let mut reply = metadata;
        reply["client_id"] = json!(id);
        reply["client_id_issued_at"] = json!(issued);
        Ok(reply)
    }

    /// The metadata of a client registered through `register_client`. Reads
    /// the registry only and never fetches a metadata document, so a caller
    /// nobody signed in cannot make the server request an address.
    pub(crate) async fn registered_client(&self, db: &Db, id: &str) -> Result<Value, OAuthError> {
        if id.len() > 255 {
            return Err(OAuthError::InvalidClient);
        }
        let client = db.get().await?;
        client
            .query_opt(
                "UPDATE core_agent_oauth_clients SET last_used_at=now() WHERE client_id=$1 AND metadata_expires_at IS NULL RETURNING metadata",
                &[&id],
            )
            .await?
            .map(|row| row.get(0))
            .ok_or(OAuthError::InvalidClient)
    }

    pub(crate) async fn client_metadata(&self, db: &mut Db, id: &str) -> Result<Value, OAuthError> {
        if id.len() > 2048 {
            return Err(OAuthError::InvalidClient);
        }
        let client = db.get().await?;
        if let Some(row) = client.query_opt("UPDATE core_agent_oauth_clients SET last_used_at=now() WHERE client_id=$1 AND (metadata_expires_at IS NULL OR metadata_expires_at>now()) RETURNING metadata", &[&id]).await? {
            return Ok(row.get(0));
        }
        let url = url::Url::parse(id).map_err(|_| OAuthError::InvalidClient)?;
        let raw_path = id
            .split_once("://")
            .and_then(|(_, rest)| rest.find('/').map(|at| &rest[at..]))
            .unwrap_or("")
            .split('?')
            .next()
            .unwrap_or("");
        if url.scheme() != "https"
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.query().is_some()
            || raw_path.len() < 2
            || raw_path.split('/').any(|part| {
                matches!(
                    part.to_ascii_lowercase().replace("%2e", ".").as_str(),
                    "." | ".."
                )
            })
            || id.contains('\\')
            || id.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(OAuthError::InvalidClient);
        }
        let limit = self
            .settings
            .get_global(&**client, OAUTH_REQUESTS_PER_MINUTE)
            .await?
            .as_u64()
            .ok_or(Error::Invalid)? as u32;
        // Consent is signed-in; additionally bound all cache-miss fetches on
        // this node so URL churn cannot turn it into an outbound request proxy.
        if !self.metadata_throttle.allow("metadata", limit) {
            return Err(OAuthError::SlowDown);
        }
        // The fetch may take its whole timeout: the unit's connection goes
        // back to the pool meanwhile (ADR 38).
        db.release();
        let (metadata, seconds) = match self.fetch_document(id).await {
            Ok(fetched) => fetched,
            Err(error) => {
                let trail = Trail::default();
                self.record_refused(db, connect_log::FETCH, Who::Nobody, id, trail, &error)
                    .await;
                return Err(error);
            }
        };
        let name = metadata["client_name"].as_str().unwrap_or_default();
        self.record_step(db, connect_log::FETCH, Who::Nobody, id, name)
            .await?;
        if seconds > 0 {
            let client = db.get().await?;
            client.execute("INSERT INTO core_agent_oauth_clients(client_id,metadata,metadata_expires_at) VALUES($1,$2,now()+make_interval(secs => $3::double precision)) ON CONFLICT(client_id) DO UPDATE SET metadata=$2,last_used_at=now(),metadata_expires_at=excluded.metadata_expires_at", &[&id, &metadata, &(seconds as f64)]).await?;
        }
        Ok(metadata)
    }

    /// The metadata a client ID document holds now, and how long it may be
    /// cached.
    async fn fetch_document(&self, id: &str) -> Result<(Value, i32), OAuthError> {
        // A fetch can fail for a moment, so this one says to try again.
        let unreadable =
            || OAuthError::ClientDocument("could not be read. Start sign-in again from the app");
        let reply = self
            .integration
            .send(
                Origin::System,
                &Call {
                    system: "oauth-client".into(),
                    operation: "metadata.fetch".into(),
                    ..Call::default()
                },
                Outgoing::get(id)
                    .public_https()
                    .header("Accept", "application/json")
                    .timeout(Duration::from_secs(5))
                    .max_body_bytes(16 * 1024),
            )
            .await
            .map_err(|_| unreadable())?;
        if reply.status != 200
            || !reply
                .headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| {
                    v.split(';').next().is_some_and(|v| {
                        v == "application/json"
                            || (v.starts_with("application/") && v.ends_with("+json"))
                    })
                })
        {
            return Err(unreadable());
        }
        let document = reply.json().ok_or_else(unreadable)?;
        let metadata = ClientRegistration::from_document(id, document)?;
        let cache = reply
            .headers
            .get("cache-control")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let mut seconds = 300_i32;
        for directive in cache
            .split(',')
            .map(|directive| directive.trim().to_ascii_lowercase())
        {
            if directive == "no-store" || directive == "no-cache" {
                seconds = 0;
                break;
            }
            if let Some(age) = directive
                .strip_prefix("max-age=")
                .and_then(|age| age.trim_matches('"').parse::<i32>().ok())
            {
                seconds = age.clamp(0, 3600);
            }
        }
        if let Some(age) = reply
            .headers
            .get("age")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<i32>().ok())
        {
            seconds = seconds.saturating_sub(age.max(0)).max(0);
        }
        Ok((metadata, seconds))
    }
}
