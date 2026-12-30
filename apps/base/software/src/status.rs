//! Software Status and installed-asset lookup: capture database facts first,
//! release the unit's connection before reading release trust, uploads and
//! local release metadata from disk, then recheck authority and resolve
//! `installed_asset` against the database (ADR 38).
use crate::{backup, cancel_state, jobs, release_proof, review, transport, Software, MANAGE, VIEW};
use bilibi_authz::{authorize_operator, effective_capabilities};
use bilibi_database::{Db, Error, Result};
use bilibi_system_instance::Instance;
use bilibi_tenancy::Scope;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

/// Local release facts read from disk outside any database checkout.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct LocalRelease {
    pub release: u64,
    pub sha: Option<String>,
    pub setup_commit: Value,
}

pub(crate) fn read_local_release(paths: &transport::Paths) -> Option<LocalRelease> {
    let release = paths.current()?;
    let dir = paths.release(release);
    let sha = transport::expected_checksum(&dir).ok();
    let setup_commit = std::fs::read(dir.join("release.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .map_or(Value::Null, |recipe| recipe["setup"]["commit"].clone());
    Some(LocalRelease {
        release,
        sha,
        setup_commit,
    })
}

struct StatusDiskFacts {
    release_trust: Value,
    uploads: Vec<Value>,
    local_release: Option<LocalRelease>,
    backup: Option<backup::Record>,
}

pub(crate) struct ReleasesDiskFacts {
    pub uploads: Vec<Value>,
    pub policy: Option<release_proof::Policy>,
    pub trust: Value,
    pub local_release: Option<LocalRelease>,
    pub release_record: Option<Value>,
}

pub(crate) fn read_releases_disk(paths: &transport::Paths) -> ReleasesDiskFacts {
    let uploads = paths
        .uploads()
        .into_iter()
        .map(|(bundle, mut facts)| {
            facts["bundle"] = json!(bundle);
            facts
        })
        .collect();
    let (policy, trust) = release_proof::read_facts(paths);
    let local_release = read_local_release(paths);
    let release_record = crate::update::read_release_record(paths);
    ReleasesDiskFacts {
        uploads,
        policy,
        trust,
        local_release,
        release_record,
    }
}

fn read_status_disk(paths: &transport::Paths) -> StatusDiskFacts {
    let release_trust = release_proof::read_facts(paths).1;
    let uploads = paths
        .uploads()
        .into_iter()
        .map(|(bundle, facts)| {
            json!({"bundle": bundle, "release": facts["release"], "from": facts["from"]["label"]})
        })
        .collect();
    let local_release = read_local_release(paths);
    StatusDiskFacts {
        release_trust,
        uploads,
        local_release,
        backup: backup::read(paths),
    }
}

impl Software {
    /// Match the already-read local release and program checksum to successful
    /// install history without touching disk.
    pub(crate) async fn installed_asset_from_local(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        local: Option<&LocalRelease>,
    ) -> Result<Value> {
        let Some(local) = local else {
            return Ok(Value::Null);
        };
        let row = client
            .query_opt(
                "SELECT id, result->'github' FROM base_software_jobs WHERE tenant_id=$1 AND kind='install' AND state='done' AND result->>'release'=$2 AND result->>'sha256'=$3 ORDER BY id DESC LIMIT 1",
                &[&scope.tenant(), &local.release.to_string(), &local.sha],
            )
            .await?;
        let mut github = row
            .as_ref()
            .and_then(|row| row.get::<_, Option<Value>>(1))
            .unwrap_or(Value::Null);
        if github.is_object() && github["setup_commit"].is_null() {
            github["setup_commit"] = local.setup_commit.clone();
        }
        Ok(json!({
            "local_release": local.release,
            "program_sha256": local.sha,
            "github": github,
            "job": row.as_ref().map(|row| row.get::<_, i64>(0)),
        }))
    }

    /// Installed composition and exact asset, active or recent jobs, and Undo.
    pub async fn status(&self, db: &mut Db, scope: &Scope) -> Result<Value> {
        {
            let client = db.get().await?;
            authorize_operator(&**client, scope, VIEW).await?;
        }
        db.release();
        let disk = match self.paths.clone() {
            Some(paths) => Some(
                tokio::task::spawn_blocking(move || read_status_disk(&paths))
                    .await
                    .map_err(|_| Error::Internal)?,
            ),
            None => None,
        };
        let (instance, job, undo, backups, keep, plugins, recent, nightly) = {
            let client = db.get().await?;
            authorize_operator(&**client, scope, VIEW).await?;
            let tenant = scope.tenant();
            let instance = Instance::resolve(&self.settings, &**client).await?;
            let active = jobs::active(&**client, tenant).await?;
            let recent = jobs::recent(&**client, tenant, 10).await?;
            let shown = match &active {
                Some(job) => Some(job.clone()),
                None => recent.first().cloned(),
            };
            let mut job = match shown {
                Some(job) => {
                    let mut value = job.json();
                    value["result"] = json!(jobs::with_loss(job.result.clone()));
                    value["steps"] =
                        Value::Array(jobs::steps_json(&**client, tenant, job.id).await?);
                    value["cancel"] = json!(cancel_state(&**client, tenant, &job).await?);
                    value
                }
                None => Value::Null,
            };
            let undo = match jobs::last_done(&**client, tenant).await? {
                Some(done) if active.is_none() => match review::undo_facts(&done) {
                    Ok(facts) => {
                        let backup_at = if facts.restores_backup {
                            jobs::backup_time(&**client, tenant, &done).await?
                        } else {
                            None
                        };
                        json!({"available": true, "job": done.id, "restores_backup": facts.restores_backup,
                                        "release": facts.release, "previous_release": facts.previous_release,
                                        "backup_at": backup_at})
                    }
                    Err(reason) => json!({"available": false, "job": done.id, "reason": reason}),
                },
                Some(done) => {
                    json!({"available": false, "job": done.id, "reason": "A job is waiting or running."})
                }
                None => {
                    json!({"available": false, "reason": "Nothing to undo: no change has finished on this instance."})
                }
            };
            let (mut backups, keep) = jobs::backups_json(&**client, tenant).await?;
            let can_manage = effective_capabilities(&**client, scope)
                .await?
                .contains(MANAGE);
            if !can_manage {
                jobs::hide_backup_files(&mut job, &mut backups);
            }
            let plugins = jobs::plugins_json(&**client, tenant).await?;
            let on = self.settings.get_global(&**client, backup::NIGHTLY).await? != false;
            let copy_folder = self
                .settings
                .get_global(&**client, backup::COPY_FOLDER)
                .await?;
            let copy_configured = copy_folder.as_str().is_some_and(|value| !value.is_empty());
            let nightly = disk
                .as_ref()
                .map(|disk| backup::json(disk.backup.as_ref(), on, copy_configured, can_manage));
            (instance, job, undo, backups, keep, plugins, recent, nightly)
        };
        let (release_trust, uploads, installed_asset) = match disk {
            None => (None, Vec::new(), Value::Null),
            Some(disk) => {
                let client = db.get().await?;
                let installed = self
                    .installed_asset_from_local(&**client, scope, disk.local_release.as_ref())
                    .await?;
                (Some(disk.release_trust), disk.uploads, installed)
            }
        };
        db.release();
        Ok(json!({
            "instance": review::instance_json(&instance),
            "release_trust": release_trust,
            "installed": review::installed_json(&self.composition),
            "installed_asset": installed_asset,
            "plugins": plugins,
            "uploads": uploads,
            "nightly_backup": nightly,
            "backups": backups,
            "backup_rule": jobs::backup_rule(keep),
            "job": job,
            "undo": undo,
            "jobs": recent.iter().map(|job| json!({"id": job.id, "kind": job.kind, "state": job.state,
                "summary": job.review["summary"], "worker": job.worker, "requested_at": job.requested_at, "finished_at": job.finished_at})).collect::<Vec<_>>(),
        }))
    }
}
