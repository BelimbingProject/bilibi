//! Tenant file retention rules for `core/document` (`core.document.retention_days`
//! and `core.document.retention_from_expiry`).
use crate::store::{On, Store};
use crate::{files, Document, FieldError, Source, WriteError, WriteResult};
use bilibi_artifacts::{Operation, Owner, Reference};
use bilibi_database::{Error, MutationTransaction};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::Target;
use bilibi_tenancy::{ReadClient, Scope};
use jiff::{civil::Date, Span};
use std::time::{Duration, SystemTime};

/// Matches `base/artifacts`' 200-year maximum retention horizon with one hour of
/// clock margin so a computed date never slips past the guard during a commit.
const MAX_HORIZON: Duration = Duration::from_secs(200 * 365 * 24 * 3600 - 3600);

#[derive(Clone, Copy, Debug)]
struct Policy {
    days: i64,
    from_expiry: bool,
}

impl Store<'_> {
    async fn retention_policy(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
    ) -> WriteResult<Policy> {
        let days = self
            .settings
            .get(
                client,
                scope,
                Target::Tenant,
                crate::contributions::RETENTION_DAYS,
            )
            .await?
            .value
            .as_i64()
            .ok_or(Error::Internal)?;
        if !(0..=36500).contains(&days) {
            return Err(Error::Internal.into());
        }
        let from_expiry = self
            .settings
            .get(
                client,
                scope,
                Target::Tenant,
                crate::contributions::RETENTION_FROM_EXPIRY,
            )
            .await?
            .value
            .as_bool()
            .ok_or(Error::Internal)?;
        Ok(Policy { days, from_expiry })
    }

    async fn company_timezone(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        company: OrganisationId,
    ) -> WriteResult<String> {
        let company_zone = match self
            .settings
            .get(
                client,
                scope,
                Target::Company(company),
                bilibi_datetime::TIMEZONE_KEY,
            )
            .await
        {
            Ok(found) => found
                .value
                .as_str()
                .filter(|z| bilibi_datetime::valid_timezone(z))
                .map(str::to_owned),
            Err(Error::Forbidden | Error::NotFound | Error::Invalid) => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(zone) = company_zone {
            return Ok(zone);
        }
        match self
            .settings
            .get(client, scope, Target::Tenant, bilibi_datetime::TIMEZONE_KEY)
            .await
        {
            Ok(found) => Ok(found
                .value
                .as_str()
                .filter(|z| bilibi_datetime::valid_timezone(z))
                .unwrap_or(bilibi_datetime::DEFAULT_TIMEZONE)
                .to_owned()),
            Err(Error::Forbidden | Error::NotFound | Error::Invalid) => {
                Ok(bilibi_datetime::DEFAULT_TIMEZONE.to_owned())
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn expiry_retain_until(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        company: OrganisationId,
        expires_on: Date,
        days: i64,
    ) -> WriteResult<SystemTime> {
        let zone = self.company_timezone(client, scope, company).await?;
        let end_date = expires_on
            .checked_add(Span::new().days(days + 1))
            .map_err(|_| {
                WriteError::field("expires_on", "exceeds the maximum file retention horizon")
            })?;
        let instant = end_date
            .at(0, 0, 0, 0)
            .in_tz(&zone)
            .map_err(|_| Error::Internal)?
            .timestamp();
        let target = SystemTime::from(instant);
        let limit = SystemTime::now().checked_add(MAX_HORIZON);
        if limit.is_none_or(|max| target > max) {
            return Err(WriteError::Invalid(vec![FieldError::new(
                "expires_on",
                "exceeds the maximum file retention horizon",
            )]));
        }
        Ok(target)
    }

    /// Validates `expires_on` against Base's maximum retention horizon when
    /// expiry-anchored retention is active, so preview and commit fail equally.
    pub(crate) async fn check_expiry_retention_horizon(
        &self,
        on: On<'_>,
        scope: &Scope,
        company: i64,
        source: Source,
        expires_on: Option<Date>,
    ) -> WriteResult<()> {
        if source != Source::Internal {
            return Ok(());
        }
        let Some(expires_on) = expires_on else {
            return Ok(());
        };
        let policy = self.retention_policy(on.client(), scope).await?;
        if !policy.from_expiry || policy.days == 0 {
            return Ok(());
        }
        let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
        self.expiry_retain_until(on.client(), scope, company, expires_on, policy.days)
            .await?;
        Ok(())
    }

    /// Mirrors `Artifacts::retain_in`'s owner authorization during `prepare_update`
    /// when changing `expires_on` may extend retention on clean existing files.
    pub(crate) async fn check_update_retention_access(
        &self,
        on: On<'_>,
        scope: &Scope,
        before: &Document,
        after: &Document,
    ) -> WriteResult<()> {
        if after.source != Source::Internal || after.expires_on == before.expires_on {
            return Ok(());
        }
        let Some(expires_on) = after.expires_on else {
            return Ok(());
        };
        let policy = self.retention_policy(on.client(), scope).await?;
        if !policy.from_expiry || policy.days == 0 {
            return Ok(());
        }
        let company = OrganisationId::new(after.company_id).map_err(|_| Error::Internal)?;
        let target = self
            .expiry_retain_until(on.client(), scope, company, expires_on, policy.days)
            .await?;
        if target <= SystemTime::now() {
            return Ok(());
        }
        let row = on
            .client()
            .query_opt(
                "SELECT f.subject::text AS subject
                 FROM core_document_revisions r
                 JOIN core_document_files f ON f.tenant_id=r.tenant_id AND f.artifact_id=r.artifact_id
                 WHERE r.tenant_id=$1 AND r.document_id=$2 AND r.artifact_id IS NOT NULL
                 ORDER BY r.id
                 LIMIT 1",
                &[&scope.tenant(), &after.id],
            )
            .await?;
        let Some(row) = row else {
            return Ok(());
        };
        let subject: String = row.get("subject");
        let reference = Reference {
            subject,
            kind: files::FILE_KIND.into(),
        };
        files::FILES
            .authorize(
                on.client(),
                scope,
                company,
                Operation::Retain,
                Some(&reference),
            )
            .await?;
        Ok(())
    }

    /// Captures the tenant retention rule when each private revision is attached
    /// or promoted: uses `expires_on + days` when `retention_from_expiry` is on
    /// and `expires_on` is set (keeping the file via `keep_in` if that window
    /// already elapsed), otherwise uses attachment time + `days`, or `keep_in`
    /// when `days == 0`.
    pub(crate) async fn retain_new_file(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        artifact_id: Option<&str>,
        expires_on: Option<Date>,
    ) -> WriteResult<()> {
        let Some(artifact_id) = artifact_id else {
            return Ok(());
        };
        let policy = self.retention_policy(tx.sql(), scope).await?;
        let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
        if policy.days == 0 {
            // A library file lives as long as its revision: the installation's
            // Artifact expiry, meant for exports, never removes it (#582).
            self.artifacts
                .for_owner(scope, company, &files::FILES)
                .keep_in(tx, artifact_id)
                .await
                .map_err(files::artifact_error)?;
            return Ok(());
        }
        if policy.from_expiry {
            if let Some(expires_on) = expires_on {
                let target = self
                    .expiry_retain_until(tx.sql(), scope, company, expires_on, policy.days)
                    .await?;
                let owned = self.artifacts.for_owner(scope, company, &files::FILES);
                if target > SystemTime::now() {
                    owned
                        .retain_in(
                            tx,
                            artifact_id,
                            target,
                            Some("tenant document retention rule (expiry-anchored)"),
                        )
                        .await
                        .map_err(files::artifact_error)?;
                } else {
                    owned
                        .keep_in(tx, artifact_id)
                        .await
                        .map_err(files::artifact_error)?;
                }
                return Ok(());
            }
        }
        let until = SystemTime::now()
            .checked_add(Duration::from_secs(policy.days as u64 * 86_400))
            .ok_or(Error::Internal)?;
        self.artifacts
            .for_owner(scope, company, &files::FILES)
            .retain_in(
                tx,
                artifact_id,
                until,
                Some("tenant document retention rule"),
            )
            .await
            .map_err(files::artifact_error)?;
        Ok(())
    }

    /// Extends clean revisions of `document` to `expires_on + days` when
    /// expiry-anchored retention is active and the new target is later than any
    /// existing Base retention bound; existing irreversible bounds are never
    /// shortened.
    pub(crate) async fn extend_expiry_retention(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        document: &Document,
    ) -> WriteResult<()> {
        if document.source != Source::Internal {
            return Ok(());
        }
        let Some(expires_on) = document.expires_on else {
            return Ok(());
        };
        let policy = self.retention_policy(tx.sql(), scope).await?;
        if !policy.from_expiry || policy.days == 0 {
            return Ok(());
        }
        let company = OrganisationId::new(document.company_id).map_err(|_| Error::Internal)?;
        let target = self
            .expiry_retain_until(tx.sql(), scope, company, expires_on, policy.days)
            .await?;
        if target <= SystemTime::now() {
            return Ok(());
        }
        let artifacts: Vec<String> = tx
            .sql()
            .query(
                "SELECT artifact_id FROM core_document_revisions WHERE tenant_id=$1 AND document_id=$2 AND artifact_id IS NOT NULL ORDER BY id",
                &[&scope.tenant(), &document.id],
            )
            .await
            .map_err(Error::from)?
            .into_iter()
            .map(|row| row.get(0))
            .collect();
        let owned = self.artifacts.for_owner(scope, company, &files::FILES);
        for artifact_id in artifacts {
            match owned
                .retain_in(
                    tx,
                    &artifact_id,
                    target,
                    Some("tenant document retention rule (expiry-anchored)"),
                )
                .await
            {
                Ok(_) | Err(bilibi_artifacts::Error::RetentionNotExtended) => {}
                Err(error) => return Err(files::artifact_error(error)),
            }
        }
        Ok(())
    }
}
