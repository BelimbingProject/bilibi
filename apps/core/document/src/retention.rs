//! Tenant file retention rules for `core/document` (`core.document.retention_days`
//! and `core.document.retention_from_expiry`).
use crate::store::{On, Store};
use crate::{files, Document, Source, WriteError, WriteResult};
use bilibi_artifacts::{Operation, Owner, Reference, Retention};
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_settings::Target;
use bilibi_tenancy::{reaches_work_company, AccountKind, ReadClient, Scope};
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

impl FileRetention {
    fn deadline(self, attached_at: SystemTime, now: SystemTime) -> Result<Option<SystemTime>> {
        match self.expiry {
            Some(until) => Ok(Some(until)),
            None if self.policy.days > 0 => {
                let anchor = if self.policy.from_expiry {
                    attached_at
                } else {
                    now
                };
                self.policy.attachment_end(anchor).map(Some)
            }
            None => Ok(None),
        }
    }

    pub(crate) fn future_expiry(self) -> Option<SystemTime> {
        self.expiry.filter(|until| *until > SystemTime::now())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ExpiryHorizon {
    Reject,
    ClampAfterScan,
    Existing,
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
    pub(crate) async fn require_retention_workplace(
        &self,
        on: On<'_>,
        scope: &Scope,
        company: OrganisationId,
    ) -> WriteResult<()> {
        if scope.principal().is_none() && scope.actor().kind() == AccountKind::Staff {
            let desk = match on {
                On::Commit(tx) => {
                    self.authentication
                        .require_work_company(tx, scope, company)
                        .await
                }
                On::Preview(client) => {
                    let live = self.authentication.reprove(client, scope).await?;
                    if reaches_work_company(client, &live, company).await? {
                        Ok(())
                    } else {
                        Err(Error::Forbidden)
                    }
                }
            };
            desk.map_err(|error| match error {
                Error::Forbidden => WriteError::Forbidden,
                error => error.into(),
            })?;
            bilibi_company::require_writable(on.client(), scope, company.get(), on.locks())
                .await
                .map_err(|error| match error {
                    bilibi_company::WriteError::Archived => WriteError::Forbidden,
                    bilibi_company::WriteError::NotFound => WriteError::NotFound,
                    bilibi_company::WriteError::Access(error) => error.into(),
                    _ => Error::Internal.into(),
                })?;
        }
        Ok(())
    }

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
            Err(Error::Invalid) => Ok(bilibi_datetime::DEFAULT_TIMEZONE.to_owned()),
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
        let expiry =
            if let Some(date) = expires_on.filter(|_| policy.from_expiry && policy.days > 0) {
                let zone = self.company_timezone(client, scope, company).await?;
                Some((date, zone))
            } else {
                None
            };
        Self::retention_with_policy(
            policy,
            expiry.as_ref().map(|(date, zone)| (*date, zone.as_str())),
            Retention::latest_deadline(SystemTime::now()),
            horizon,
        )
    }

    fn retention_with_policy(
        policy: Policy,
        expiry: Option<(Date, &str)>,
        latest: SystemTime,
        horizon: ExpiryHorizon,
    ) -> WriteResult<FileRetention> {
        let Some((expires_on, zone)) = expiry else {
            return Ok(FileRetention {
                policy,
                expiry: None,
            });
        };
        let deadline = expiry_end(expires_on, policy.days, zone)?;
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
            (_, ExpiryHorizon::Existing) => latest,
        };
        Ok(FileRetention {
            policy,
            expiry: Some(expiry),
        })
    }

    pub(crate) async fn prepare_attachment_retention(
        &self,
        on: On<'_>,
        scope: &Scope,
        company: OrganisationId,
        expires_on: Option<Date>,
        pending: bool,
    ) -> WriteResult<FileRetention> {
        let retention = self
            .file_retention(
                on.client(),
                scope,
                company,
                expires_on,
                ExpiryHorizon::Reject,
            )
            .await?;
        let now = SystemTime::now();
        if pending
            && retention
                .deadline(now, now)?
                .is_some_and(|until| until > now)
        {
            self.require_retention_workplace(on, scope, company).await?;
        }
        Ok(retention)
    }

    pub(crate) async fn prepare_update_retention(
        &self,
        on: On<'_>,
        scope: &Scope,
        before: &Document,
        after: &Document,
    ) -> WriteResult<Option<SystemTime>> {
        if after.source != Source::Internal || after.expires_on == before.expires_on {
            return Ok(None);
        }
        let client = on.client();
        let row = client
            .query_opt(
                "SELECT max(f.subject::text) AS subject,
                        array_agg(r.created_at) FILTER (WHERE r.scan_status='pending') AS pending,
                        count(r.artifact_id)>0 AS has_artifact
                 FROM core_document_revisions r
                 LEFT JOIN core_document_files f ON f.tenant_id=r.tenant_id AND f.artifact_id=r.artifact_id
                 WHERE r.tenant_id=$1 AND r.document_id=$2 AND (r.scan_status='pending' OR r.artifact_id IS NOT NULL)",
                &[&scope.tenant(), &after.id],
            )
            .await?
            .ok_or(Error::Internal)?;
        let pending: Option<Vec<SystemTime>> = row.get("pending");
        let later = after.expires_on > before.expires_on;
        let has_artifact: bool = row.get("has_artifact");
        if pending.is_none() && (!later || !has_artifact) {
            return Ok(None);
        }

        let company = OrganisationId::new(after.company_id).map_err(|_| Error::Internal)?;
        let policy = self.retention_policy(client, scope).await?;
        if !policy.from_expiry || policy.days == 0 {
            return Ok(None);
        }
        let zone = self.company_timezone(client, scope, company).await?;
        let now = SystemTime::now();
        let latest = Retention::latest_deadline(now);
        let changed = Self::retention_with_policy(
            policy,
            after.expires_on.map(|date| (date, zone.as_str())),
            latest,
            if later {
                ExpiryHorizon::Reject
            } else {
                ExpiryHorizon::Existing
            },
        )?;
        let target = if later && has_artifact {
            changed.future_expiry()
        } else {
            None
        };
        let mut needs_desk = target.is_some();
        if let Some(pending) = pending.filter(|_| !needs_desk) {
            let previous = Self::retention_with_policy(
                policy,
                before.expires_on.map(|date| (date, zone.as_str())),
                latest,
                ExpiryHorizon::Existing,
            )?;
            for attached_at in pending {
                let next = changed.deadline(attached_at, now)?;
                if next.is_some_and(|until| until > now)
                    && next > previous.deadline(attached_at, now)?
                {
                    needs_desk = true;
                    break;
                }
            }
        }
        if needs_desk {
            self.require_retention_workplace(on, scope, company).await?;
        }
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
        let owned = self.artifacts.for_owner(scope, company, &files::FILES);
        let now = SystemTime::now();
        if let Some(until) = retention
            .deadline(attached_at, now)?
            .filter(|until| *until > now)
        {
            let reason = if retention.expiry.is_some() {
                Some("tenant document retention rule (expiry-anchored)")
            } else {
                Some("tenant document retention rule")
            };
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
    ) -> Result<Vec<String>> {
        Ok(client
            .query(
                "SELECT artifact_id FROM core_document_revisions WHERE tenant_id=$1 AND document_id=$2 AND scan_status='clean' AND artifact_id IS NOT NULL ORDER BY id",
                &[&scope.tenant(), &document],
            )
            .await?
            .into_iter()
            .map(|row| row.get(0))
            .collect())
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
