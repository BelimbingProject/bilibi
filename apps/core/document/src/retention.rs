//! Tenant file retention rules for `core/document` (`core.document.retention_days`
//! and `core.document.retention_from_expiry`).
use crate::store::{On, Store};
use crate::{files, Document, Source, WriteError, WriteResult};
use bilibi_artifacts::{Operation, Owner, Reference, Retention};
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::Target;
use bilibi_tenancy::{ReadClient, Scope};
use jiff::{civil::Date, Span};
use std::time::{Duration, SystemTime};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Policy {
    pub(crate) days: i64,
    pub(crate) from_expiry: bool,
}

impl Policy {
    pub(crate) fn attachment_end(self, attached_at: SystemTime) -> Result<SystemTime> {
        attached_at
            .checked_add(Duration::from_secs(self.days as u64 * 86_400))
            .ok_or(Error::Internal)
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct FileRetention {
    policy: Policy,
    expiry: Option<SystemTime>,
}

#[derive(Clone, Copy)]
pub(crate) enum ExpiryHorizon {
    Reject,
    ClampAfterScan,
}

pub(crate) fn expiry_end(expires_on: Date, days: i64, zone: &str) -> Result<Option<SystemTime>> {
    let Ok(end_date) = expires_on.checked_add(Span::new().days(days + 1)) else {
        return Ok(None);
    };
    let instant = end_date
        .at(0, 0, 0, 0)
        .in_tz(zone)
        .map_err(|_| Error::Internal)?
        .timestamp();
    Ok(Some(SystemTime::from(instant)))
}

impl Store<'_> {
    pub(crate) async fn retention_policy(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
    ) -> Result<Policy> {
        use crate::contributions::{RETENTION_DAYS, RETENTION_FROM_EXPIRY};

        let values = self
            .settings
            .resolve_many(
                client,
                scope,
                Target::Tenant,
                &[RETENTION_DAYS, RETENTION_FROM_EXPIRY],
            )
            .await?;
        let days = values
            .get(RETENTION_DAYS)
            .and_then(|setting| setting.value.as_i64())
            .filter(|days| (0..=36500).contains(days))
            .ok_or(Error::Internal)?;
        let from_expiry = values
            .get(RETENTION_FROM_EXPIRY)
            .and_then(|setting| setting.value.as_bool())
            .ok_or(Error::Internal)?;
        Ok(Policy { days, from_expiry })
    }

    pub(crate) async fn company_timezone(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        company: OrganisationId,
    ) -> Result<String> {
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
            Err(error) => return Err(error),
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
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn file_retention(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        company: OrganisationId,
        expires_on: Option<Date>,
        horizon: ExpiryHorizon,
    ) -> WriteResult<FileRetention> {
        let policy = self.retention_policy(client, scope).await?;
        let Some(expires_on) = expires_on.filter(|_| policy.from_expiry && policy.days > 0) else {
            return Ok(FileRetention {
                policy,
                expiry: None,
            });
        };
        let zone = self.company_timezone(client, scope, company).await?;
        let deadline = expiry_end(expires_on, policy.days, &zone)?;
        let latest = Retention::latest_deadline(SystemTime::now());
        let expiry = match (deadline, horizon) {
            (Some(deadline), _) if deadline <= latest => deadline,
            (_, ExpiryHorizon::Reject) => {
                return Err(WriteError::field(
                    "expires_on",
                    "exceeds the maximum file retention horizon",
                ))
            }
            (_, ExpiryHorizon::ClampAfterScan) => {
                bilibi_module_registry::server_log!(
                    Warning,
                    "document scan settlement: expiry retention exceeded the Artifact limit and was capped"
                );
                latest
            }
        };
        Ok(FileRetention {
            policy,
            expiry: Some(expiry),
        })
    }

    pub(crate) async fn prepare_update_retention(
        &self,
        on: On<'_>,
        scope: &Scope,
        before: &Document,
        after: &Document,
    ) -> WriteResult<Option<SystemTime>> {
        if after.source != Source::Internal || after.expires_on <= before.expires_on {
            return Ok(None);
        }
        let client = on.client();
        let row = client
            .query_opt(
                "SELECT f.subject::text AS subject
                 FROM core_document_revisions r
                 LEFT JOIN core_document_files f ON f.tenant_id=r.tenant_id AND f.artifact_id=r.artifact_id
                 WHERE r.tenant_id=$1 AND r.document_id=$2 AND (r.scan_status='pending' OR r.artifact_id IS NOT NULL)
                 ORDER BY f.subject IS NULL,r.id
                 LIMIT 1",
                &[&scope.tenant(), &after.id],
            )
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let company = OrganisationId::new(after.company_id).map_err(|_| Error::Internal)?;
        let retention = self
            .file_retention(
                client,
                scope,
                company,
                after.expires_on,
                ExpiryHorizon::Reject,
            )
            .await?;
        let target = retention.expiry.filter(|until| *until > SystemTime::now());
        if let (On::Preview(_), Some(_), Some(subject)) =
            (on, target, row.get::<_, Option<String>>("subject"))
        {
            let reference = Reference {
                subject,
                kind: files::FILE_KIND.into(),
            };
            files::FILES
                .authorize(client, scope, company, Operation::Retain, Some(&reference))
                .await?;
        }
        Ok(target)
    }

    pub(crate) async fn retain_new_file(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        artifact_id: Option<&str>,
        retention: FileRetention,
        attached_at: SystemTime,
    ) -> WriteResult<()> {
        let Some(artifact_id) = artifact_id else {
            return Ok(());
        };
        let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
        let now = SystemTime::now();
        let policy = retention.policy;
        let (until, reason) = if let Some(expiry) = retention.expiry {
            (
                Some(expiry),
                Some("tenant document retention rule (expiry-anchored)"),
            )
        } else if policy.days > 0 {
            (
                Some(policy.attachment_end(if policy.from_expiry { attached_at } else { now })?),
                Some("tenant document retention rule"),
            )
        } else {
            (None, None)
        };
        let owned = self.artifacts.for_owner(scope, company, &files::FILES);
        if let Some(until) = until.filter(|until| *until > SystemTime::now()) {
            owned
                .retain_in(tx, artifact_id, until, reason)
                .await
                .map_err(files::artifact_error)?;
        } else {
            owned
                .keep_in(tx, artifact_id)
                .await
                .map_err(files::artifact_error)?;
        }
        Ok(())
    }

    pub(crate) async fn expiry_artifacts(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        document: i64,
        after_revision: i32,
    ) -> Result<Vec<String>> {
        Ok(client
            .query(
                "SELECT artifact_id FROM core_document_revisions WHERE tenant_id=$1 AND document_id=$2 AND revision>$3 AND scan_status='clean' AND artifact_id IS NOT NULL ORDER BY id",
                &[&scope.tenant(), &document, &after_revision],
            )
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect())
    }

    pub(crate) async fn extend_merged_retention(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        document: &Document,
        after_revision: i32,
    ) -> WriteResult<()> {
        if document.source != Source::Internal || document.expires_on.is_none() {
            return Ok(());
        }
        let artifacts = self
            .expiry_artifacts(tx.sql(), scope, document.id, after_revision)
            .await?;
        if artifacts.is_empty() {
            return Ok(());
        }
        let company = OrganisationId::new(document.company_id).map_err(|_| Error::Internal)?;
        let retention = self
            .file_retention(
                tx.sql(),
                scope,
                company,
                document.expires_on,
                ExpiryHorizon::Reject,
            )
            .await?;
        if let Some(target) = retention.expiry.filter(|until| *until > SystemTime::now()) {
            self.extend_expiry_retention(tx, scope, document.company_id, artifacts, target)
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn extend_expiry_retention(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        company: i64,
        artifacts: Vec<String>,
        target: SystemTime,
    ) -> WriteResult<()> {
        let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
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
