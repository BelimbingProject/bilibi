//! The job and step rows of `base/software`, read and written the way its
//! README's "How a worker plugs in" describes. Every statement binds the
//! tenant the job was queued in.
use serde_json::{json, Value};
use tokio_postgres::{Client, GenericClient};

/// The channel `base/software` notifies on; the payload is the job id.
pub const CHANNEL: &str = "bilibi_software_jobs";
const TIME: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'";
const JOB_COLUMNS: &str =
    "id, tenant_id, kind, request, requested_by, undo_of, result, paused_at IS NOT NULL";

#[derive(Clone, Debug)]
pub struct Job {
    pub id: i64,
    pub tenant: i64,
    pub kind: String,
    pub request: Value,
    pub requested_by: i64,
    pub undo_of: Option<i64>,
    pub result: Option<Value>,
    /// The pause began: recorded with the pausing step by `begin_pause`.
    pub paused: bool,
}
impl Job {
    fn from_row(row: &tokio_postgres::Row) -> Self {
        Self {
            id: row.get(0),
            tenant: row.get(1),
            kind: row.get(2),
            request: row.get(3),
            requested_by: row.get(4),
            undo_of: row.get(5),
            result: row.get(6),
            paused: row.get(7),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Step {
    pub key: String,
    pub state: String,
    pub detail: Value,
}

pub async fn get(
    client: &impl GenericClient,
    tenant: i64,
    id: i64,
) -> Result<Option<Job>, tokio_postgres::Error> {
    let row = client
        .query_opt(
            &format!("SELECT {JOB_COLUMNS} FROM base_software_jobs WHERE tenant_id=$1 AND id=$2"),
            &[&tenant, &id],
        )
        .await?;
    Ok(row.as_ref().map(Job::from_row))
}
/// The job this worker was running when it was last stopped, if any.
pub async fn mine_running(
    client: &impl GenericClient,
    worker: &str,
) -> Result<Option<Job>, tokio_postgres::Error> {
    let row = client
        .query_opt(
            &format!("SELECT {JOB_COLUMNS} FROM base_software_jobs WHERE state='running' AND worker=$1 ORDER BY id LIMIT 1"),
            &[&worker],
        )
        .await?;
    Ok(row.as_ref().map(Job::from_row))
}
/// The oldest job waiting that an installer carries out: an install or an
/// undo or release-trust change. An install whose release is still being downloaded by the program (its `download` step is
/// not done) waits for that.
pub async fn next_waiting(
    client: &impl GenericClient,
) -> Result<Option<Job>, tokio_postgres::Error> {
    let row = client
        .query_opt(
            &format!("SELECT {JOB_COLUMNS} FROM base_software_jobs WHERE state='queued' AND kind IN ('install','undo','trust') AND NOT EXISTS (SELECT 1 FROM base_software_steps s WHERE s.tenant_id=base_software_jobs.tenant_id AND s.job_id=base_software_jobs.id AND s.key='download' AND s.state<>'done') ORDER BY id LIMIT 1"),
            &[],
        )
        .await?;
    Ok(row.as_ref().map(Job::from_row))
}
/// Claims a waiting job. False means someone else has it, or it was cancelled.
pub async fn claim(
    client: &impl GenericClient,
    job: &Job,
    worker: &str,
) -> Result<bool, tokio_postgres::Error> {
    let changed = client
        .execute(
            "UPDATE base_software_jobs SET state='running', worker=$3, started_at=now() WHERE tenant_id=$1 AND id=$2 AND state='queued'",
            &[&job.tenant, &job.id, &worker],
        )
        .await?;
    Ok(changed == 1)
}
pub async fn restore_job(
    client: &impl GenericClient,
    id: i64,
) -> Result<Option<(Job, String)>, tokio_postgres::Error> {
    match client
        .query_opt(
            &format!("SELECT {JOB_COLUMNS}, state FROM base_software_jobs WHERE id=$1"),
            &[&id],
        )
        .await
    {
        Ok(row) => Ok(row.as_ref().map(|row| (Job::from_row(row), row.get(8)))),
        Err(error) if table_missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}
pub async fn steps(
    client: &impl GenericClient,
    job: &Job,
) -> Result<Vec<Step>, tokio_postgres::Error> {
    let rows = client
        .query(
            "SELECT key, state, detail FROM base_software_steps WHERE tenant_id=$1 AND job_id=$2 ORDER BY seq",
            &[&job.tenant, &job.id],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| Step {
            key: row.get(0),
            state: row.get(1),
            detail: row.get::<_, Option<Value>>(2).unwrap_or(Value::Null),
        })
        .collect())
}
/// Whether the owner asked the job to stop, and which switch mode it has
/// now (`auto` or `ask`).
pub async fn watch(
    client: &impl GenericClient,
    job: &Job,
) -> Result<(bool, String), tokio_postgres::Error> {
    let row = client
        .query_one(
            "SELECT cancel_requested_at IS NOT NULL, switch FROM base_software_jobs WHERE tenant_id=$1 AND id=$2",
            &[&job.tenant, &job.id],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}
pub async fn step_set(
    client: &impl GenericClient,
    job: &Job,
    key: &str,
    state: &str,
    detail: &Value,
) -> Result<(), tokio_postgres::Error> {
    let sql = match state {
        "running" => "UPDATE base_software_steps SET state='running', started_at=now(), finished_at=NULL, detail=$4 WHERE tenant_id=$1 AND job_id=$2 AND key=$3",
        "pending" => "UPDATE base_software_steps SET detail=$4 WHERE tenant_id=$1 AND job_id=$2 AND key=$3",
        _ => "UPDATE base_software_steps SET state=$5, finished_at=now(), detail=$4 WHERE tenant_id=$1 AND job_id=$2 AND key=$3",
    };
    if state == "running" || state == "pending" {
        client
            .execute(sql, &[&job.tenant, &job.id, &key, detail])
            .await?;
    } else {
        client
            .execute(sql, &[&job.tenant, &job.id, &key, detail, &state])
            .await?;
    }
    Ok(())
}
/// Appends a step the flow needs only when something went wrong, already
/// running, after the steps the job was made with.
pub async fn step_add(
    client: &impl GenericClient,
    job: &Job,
    key: &str,
    label: &str,
    detail: &Value,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "INSERT INTO base_software_steps(tenant_id, job_id, seq, key, label, pauses, state, detail, started_at) SELECT $1::bigint, $2::bigint, coalesce(max(seq), 0) + 1, $3::text, $4::text, false, 'running', $5::jsonb, now() FROM base_software_steps WHERE tenant_id=$1 AND job_id=$2",
            &[&job.tenant, &job.id, &key, &label, detail],
        )
        .await?;
    Ok(())
}
/// The steps not reached are skipped once the job has failed or stopped.
pub async fn skip_pending(
    client: &impl GenericClient,
    job: &Job,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "UPDATE base_software_steps SET state='skipped' WHERE tenant_id=$1 AND job_id=$2 AND state IN ('pending','running')",
            &[&job.tenant, &job.id],
        )
        .await?;
    Ok(())
}
/// The job's final state and result, then the wake-up that tells the app.
pub async fn finish(
    client: &impl GenericClient,
    job: &Job,
    state: &str,
    result: &Value,
) -> Result<(), tokio_postgres::Error> {
    client
        .execute(
            "UPDATE base_software_jobs SET state=$3, result=$4, finished_at=now() WHERE tenant_id=$1 AND id=$2",
            &[&job.tenant, &job.id, &state, result],
        )
        .await?;
    client
        .execute("SELECT pg_notify($1, $2)", &[&CHANNEL, &job.id.to_string()])
        .await?;
    Ok(())
}
/// The job's final state and result, with the steps not reached skipped and
/// the add-on list the release switches on put in `base_software_plugins` in
/// the same transaction: they are recorded together or not at all, so a
/// restart never finds a running job whose steps are already skipped.
pub async fn finish_with_plugins(
    client: &mut Client,
    job: &Job,
    state: &str,
    result: &Value,
    plugins: Option<&[Value]>,
) -> Result<(), tokio_postgres::Error> {
    let tx = client.transaction().await?;
    if let Some(plugins) = plugins {
        set_plugins(&tx, job, plugins).await?;
    }
    skip_pending(&tx, job).await?;
    finish(&tx, job, state, result).await?;
    tx.commit().await
}
/// The add-ons switched on for the job's tenant, as `{id, name, publisher,
/// version, source}`.
pub async fn enabled_plugins(
    client: &impl GenericClient,
    job: &Job,
) -> Result<Vec<Value>, tokio_postgres::Error> {
    let rows = client
        .query(
            "SELECT plugin_id, name, publisher, version, source FROM base_software_plugins WHERE tenant_id=$1 AND enabled ORDER BY plugin_id",
            &[&job.tenant],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            json!({
                "id": row.get::<_, String>(0), "name": row.get::<_, String>(1),
                "publisher": row.get::<_, Option<String>>(2), "version": row.get::<_, Option<String>>(3),
                "source": row.get::<_, String>(4),
            })
        })
        .collect())
}
/// Makes the add-ons switched on exactly `plugins`: those listed are on,
/// every other one is off.
async fn set_plugins(
    client: &impl GenericClient,
    job: &Job,
    plugins: &[Value],
) -> Result<(), tokio_postgres::Error> {
    let ids: Vec<String> = plugins
        .iter()
        .filter_map(|plugin| plugin["id"].as_str().map(str::to_owned))
        .collect();
    client
        .execute(
            "UPDATE base_software_plugins SET enabled=false, job_id=$3, updated_at=now() WHERE tenant_id=$1 AND enabled AND NOT (plugin_id = ANY($2))",
            &[&job.tenant, &ids, &job.id],
        )
        .await?;
    for plugin in plugins {
        client
            .execute(
                "INSERT INTO base_software_plugins (tenant_id, plugin_id, name, publisher, version, source, enabled, job_id) VALUES ($1,$2,$3,$4,$5,$6,true,$7) ON CONFLICT (tenant_id, plugin_id) DO UPDATE SET name=EXCLUDED.name, publisher=EXCLUDED.publisher, version=EXCLUDED.version, source=EXCLUDED.source, enabled=true, job_id=EXCLUDED.job_id, updated_at=now()",
                &[
                    &job.tenant,
                    &plugin["id"].as_str().unwrap_or_default(),
                    &plugin["name"].as_str().unwrap_or_default(),
                    &plugin["publisher"].as_str(),
                    &plugin["version"].as_str(),
                    &plugin["source"].as_str().unwrap_or("catalogue"),
                    &job.id,
                ],
            )
            .await?;
    }
    Ok(())
}
/// Starts the step that begins the pause, unless a cancel landed first. In
/// one transaction with the job row locked: a cancel either arrives before
/// this and stops the job here, or the app refuses it as too late.
pub async fn begin_pause(
    client: &mut Client,
    job: &Job,
    key: &str,
    detail: &Value,
) -> Result<bool, tokio_postgres::Error> {
    let tx = client.transaction().await?;
    let cancelled: bool = tx
        .query_one(
            "SELECT cancel_requested_at IS NOT NULL FROM base_software_jobs WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
            &[&job.tenant, &job.id],
        )
        .await?
        .get(0);
    if cancelled {
        skip_pending(&tx, job).await?;
        let result = json!({"message": "Stopped before the pause, as asked. Nothing changed on this instance."});
        finish(&tx, job, "cancelled", &result).await?;
    } else {
        step_set(&tx, job, key, "running", detail).await?;
        tx.execute(
            "UPDATE base_software_jobs SET paused_at=now() WHERE tenant_id=$1 AND id=$2",
            &[&job.tenant, &job.id],
        )
        .await?;
    }
    tx.commit().await?;
    Ok(!cancelled)
}

/// How many migrations the database records; zero before the first one.
pub async fn ledger_count(client: &impl GenericClient) -> Result<i64, tokio_postgres::Error> {
    let row = client
        .query_one(
            "SELECT CASE WHEN to_regclass('bilibi_migrations') IS NULL THEN 0 ELSE (SELECT count(*) FROM bilibi_migrations) END",
            &[],
        )
        .await?;
    Ok(row.get(0))
}
/// The latest committed system-role update, from its retained audit receipt,
/// so an install can report one even when no migration was applied.
pub async fn latest_role_update(client: &impl GenericClient) -> Result<i64, tokio_postgres::Error> {
    let row = client
        .query_one(
            "SELECT coalesce(max(id),0) FROM base_audit_actions WHERE event=$1",
            &[&"authz.system_role.reconciled"],
        )
        .await?;
    Ok(row.get(0))
}

pub async fn database_size(client: &impl GenericClient) -> Result<i64, tokio_postgres::Error> {
    let row = client
        .query_one("SELECT pg_database_size(current_database())", &[])
        .await?;
    Ok(row.get(0))
}
pub async fn lock_installation(client: &impl GenericClient) -> Result<(), tokio_postgres::Error> {
    client
        .batch_execute(
            "SELECT pg_advisory_lock_shared(hashtextextended('base/system.installation-mode',0))",
        )
        .await
}

/// The installation-owned code admission policy. No stored row means the safe default.
pub async fn installation_mode(
    client: &impl GenericClient,
) -> Result<String, tokio_postgres::Error> {
    if !client
        .query_one("SELECT to_regclass('base_settings') IS NOT NULL", &[])
        .await?
        .get::<_, bool>(0)
    {
        return Ok("shared".into());
    }
    let row = client
        .query_opt(
            "SELECT value #>> '{}' FROM base_settings WHERE key='installation.mode' AND tenant_id=0 AND scope_type='global' AND scope_id=0",
            &[],
        )
        .await?;
    Ok(row
        .and_then(|row| row.get::<_, Option<String>>(0))
        .unwrap_or_else(|| "shared".into()))
}
/// What was entered after an instant, from the audit trail: the number of
/// recorded changes and how they split by kind of record. Software jobs are
/// left out, because they are what asked for this.
pub async fn changes_since(
    client: &impl GenericClient,
    since: &str,
) -> Result<Value, tokio_postgres::Error> {
    let rows = client
        .query(
            "SELECT auditable_type, count(*) FROM base_audit_mutations WHERE occurred_at > $1::text::timestamptz AND auditable_type NOT LIKE 'base/software.%' GROUP BY 1 ORDER BY 2 DESC, 1",
            &[&since],
        )
        .await?;
    let by_kind: Vec<Value> = rows
        .iter()
        .map(|row| json!({"kind": row.get::<_, String>(0), "changes": row.get::<_, i64>(1)}))
        .collect();
    let total: i64 = rows.iter().map(|row| row.get::<_, i64>(1)).sum();
    Ok(json!({"since": since, "changes": total, "by_kind": by_kind}))
}
/// Now, in seconds since 1970 on the database's clock, to time the pause.
pub async fn epoch(client: &impl GenericClient) -> Result<i64, tokio_postgres::Error> {
    let row = client
        .query_one("SELECT extract(epoch from now())::bigint", &[])
        .await?;
    Ok(row.get(0))
}
/// Now, as the UTC instant the job rows and results carry.
pub async fn now(client: &impl GenericClient) -> Result<String, tokio_postgres::Error> {
    let row = client
        .query_one(
            &format!("SELECT to_char(now() AT TIME ZONE 'UTC', {TIME})"),
            &[],
        )
        .await?;
    Ok(row.get(0))
}

/// The software history (jobs, steps, add-ons) as JSON, taken before a
/// restore so the restore cannot erase what it is part of: for each table
/// its columns (so the table can be made again) and its rows.
const HISTORY_TABLES: [&str; 4] = [
    "base_settings",
    "base_software_jobs",
    "base_software_steps",
    "base_software_plugins",
];
/// Audit rows selected for replay after a restore (table and row predicate).
/// See the restore caveats in the installer README.
const AUDIT_TABLES: [(&str, &str); 2] = [
    (
        "base_audit_actions",
        "starts_with(event, 'software.') OR starts_with(event, 'step_up.')",
    ),
    (
        "base_audit_mutations",
        "auditable_type IN ('base/software.job', 'user.bootstrap', 'user.ownership_transfer')",
    ),
];
/// Takes the history aside: for each table its columns (so a history table
/// can be made again) and its rows. The audit rows are those after `since`
/// (the instant of the backup); an empty `since` takes none.
pub async fn history(
    client: &impl GenericClient,
    since: &str,
) -> Result<Value, tokio_postgres::Error> {
    let mut tables = serde_json::Map::new();
    let wanted = HISTORY_TABLES
        .iter()
        .map(|table| {
            let order = if *table == "base_software_plugins" {
                "tenant_id, plugin_id"
            } else {
                "id"
            };
            let predicate = if *table == "base_settings" {
                " WHERE key='installation.mode' AND tenant_id=0 AND scope_type='global' AND scope_id=0"
            } else {
                ""
            };
            (*table, format!("SELECT row_to_json(t)::jsonb FROM {table} t{predicate} ORDER BY {order}"), false)
        })
        .chain(AUDIT_TABLES.iter().map(|(table, which)| {
            (
                *table,
                format!("SELECT row_to_json(t)::jsonb FROM {table} t WHERE occurred_at > $1::text::timestamptz AND ({which}) ORDER BY id"),
                true,
            )
        }));
    for (table, sql, after) in wanted {
        let rows = match (after, since.is_empty()) {
            (true, true) => Vec::new(),
            (true, false) => client.query(&sql, &[&since]).await?,
            (false, _) => client.query(&sql, &[]).await?,
        };
        let columns = client
            .query(
                "SELECT a.attname::text, format_type(a.atttypid, a.atttypmod), a.attnotnull FROM pg_attribute a WHERE a.attrelid = to_regclass($1) AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
                &[&table],
            )
            .await?;
        tables.insert(
            table.to_owned(),
            json!({
                "columns": columns.iter().map(|row| json!({"name": row.get::<_, String>(0), "type": row.get::<_, String>(1), "not_null": row.get::<_, bool>(2)})).collect::<Vec<_>>(),
                "rows": rows.iter().map(|row| row.get::<_, Value>(0)).collect::<Vec<_>>(),
            }),
        );
    }
    Ok(Value::Object(tables))
}
/// Whether the three history tables exist.
pub async fn history_tables_exist(
    client: &impl GenericClient,
) -> Result<bool, tokio_postgres::Error> {
    for table in HISTORY_TABLES {
        let exists: bool = client
            .query_one("SELECT to_regclass($1) IS NOT NULL", &[&table])
            .await?
            .get(0);
        if !exists {
            return Ok(false);
        }
    }
    Ok(true)
}
/// Makes the history tables again from the saved history, with their columns
/// and nothing else, so a failed restore can still record its outcome.
pub async fn recreate_tables(
    client: &impl GenericClient,
    history: &Value,
) -> Result<(), tokio_postgres::Error> {
    for table in HISTORY_TABLES {
        let columns: Vec<String> = history[table]["columns"]
            .as_array()
            .map(|list| {
                list.iter()
                    .filter_map(|column| {
                        Some(format!(
                            "\"{}\" {}{}",
                            column["name"].as_str()?.replace('"', "\"\""),
                            column["type"].as_str()?,
                            if column["not_null"].as_bool()? {
                                " NOT NULL"
                            } else {
                                ""
                            }
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !columns.is_empty() {
            client
                .batch_execute(&format!(
                    "CREATE TABLE IF NOT EXISTS {table} ({})",
                    columns.join(", ")
                ))
                .await?;
        }
    }
    Ok(())
}
/// Puts the history back after a restore, into whatever shape the restored
/// tables have (a column the restored release lacks is left out). Returns
/// the rows carried and the rows that did not fit, in plain words.
pub async fn restore_history(
    client: &impl GenericClient,
    history: &Value,
) -> Result<(i64, Vec<String>), tokio_postgres::Error> {
    let policy = history["base_settings"]["rows"]
        .as_array()
        .and_then(|rows| rows.first());
    if let Some(row) = policy {
        client.execute(
            "WITH removed AS (DELETE FROM base_settings WHERE key='installation.mode' AND tenant_id=0 AND scope_type='global' AND scope_id=0 RETURNING id) INSERT INTO base_settings OVERRIDING SYSTEM VALUE SELECT r.* FROM (SELECT count(*) FROM removed) d CROSS JOIN LATERAL jsonb_populate_record(NULL::base_settings, jsonb_set($1, '{id}', to_jsonb((SELECT COALESCE(max(id),0)+1 FROM base_settings)))) r",
            &[row],
        ).await?;
    } else {
        client.execute("DELETE FROM base_settings WHERE key='installation.mode' AND tenant_id=0 AND scope_type='global' AND scope_id=0", &[]).await?;
    }
    client.execute("SELECT setval(pg_get_serial_sequence('base_settings', 'id'), coalesce((SELECT max(id) FROM base_settings), 0) + 1, false)", &[]).await?;
    let mut carried = 0;
    let mut problems = Vec::new();
    let mut present = Vec::new();
    let all: Vec<&str> = HISTORY_TABLES
        .iter()
        .copied()
        .chain(AUDIT_TABLES.iter().map(|(table, _)| *table))
        .collect();
    for table in all.iter().copied() {
        let exists: bool = client
            .query_one("SELECT to_regclass($1) IS NOT NULL", &[&table])
            .await?
            .get(0);
        if exists {
            present.push(table);
        } else {
            problems.push(format!(
                "{table} does not exist in the restored database; its {} rows were not carried",
                history[table]["rows"].as_array().map_or(0, Vec::len)
            ));
        }
    }
    // Add-ons and steps point at jobs, so they are emptied first and refilled last.
    // The audit rows are only added to: that ledger is never emptied.
    for table in present
        .iter()
        .rev()
        .filter(|table| **table != "base_settings" && HISTORY_TABLES.contains(table))
    {
        client.execute(&format!("DELETE FROM {table}"), &[]).await?;
    }
    for table in all.iter().copied() {
        if table == "base_settings" || !present.contains(&table) {
            continue;
        }
        let columns: Vec<String> = client
            .query(
                "SELECT column_name FROM information_schema.columns WHERE table_schema='public' AND table_name=$1",
                &[&table],
            )
            .await?
            .iter()
            .map(|row| row.get(0))
            .collect();
        let rows = history[table]["rows"].as_array();
        let audit = AUDIT_TABLES.iter().any(|(name, _)| *name == table);
        let partition_month = if audit
            && columns.iter().any(|name| name == "partition_month")
            && rows.is_some_and(|rows| !rows.is_empty())
        {
            client
                .execute("SELECT base_audit_prepare_partitions()", &[])
                .await?;
            let month = client
                .query_one(
                    "SELECT date_trunc('month', clock_timestamp() AT TIME ZONE 'UTC')::date::text",
                    &[],
                )
                .await?;
            Some(month.get::<_, String>(0))
        } else {
            None
        };
        for row in rows.into_iter().flatten() {
            let mut kept: serde_json::Map<String, Value> = row
                .as_object()
                .map(|fields| {
                    fields
                        .iter()
                        .filter(|(name, _)| columns.contains(name))
                        .map(|(name, value)| (name.clone(), value.clone()))
                        .collect()
                })
                .unwrap_or_default();
            if audit {
                // Append the original evidence to the restored chain. Its
                // previous link may depend on changes the restore discarded.
                kept.remove("chain_seq");
                kept.remove("chain_hash");
                if let Some(month) = &partition_month {
                    kept.insert("partition_month".into(), json!(month));
                }
            }
            let inserted = client
                .execute(
                    &format!("INSERT INTO {table} OVERRIDING SYSTEM VALUE SELECT * FROM jsonb_populate_record(NULL::{table}, $1)"),
                    &[&Value::Object(kept)],
                )
                .await;
            match inserted {
                Ok(_) => carried += 1,
                Err(error) => problems.push(format!(
                    "{table}: one row was not carried ({})",
                    short(&error)
                )),
            }
        }
        if table != "base_software_plugins" {
            client
                .execute(
                    &format!("SELECT setval(pg_get_serial_sequence('{table}', 'id'), coalesce((SELECT max(id) FROM {table}), 0) + 1, false)"),
                    &[],
                )
                .await?;
        }
    }
    Ok((carried, problems))
}
/// Lets the app record again the outcome of a carried job whose recorded
/// outcome is not in the restored audit trail. A column or table the
/// restored release lacks leaves the jobs as they are.
pub async fn unsettle_unrecorded(client: &impl GenericClient) {
    let _ = client
        .execute(
            "UPDATE base_software_jobs SET settled_at = NULL WHERE settled_at IS NOT NULL AND NOT EXISTS (SELECT 1 FROM base_audit_mutations m WHERE m.auditable_type = 'base/software.job' AND m.auditable_id = base_software_jobs.id::text AND m.new_values->>'state' IN ('done','failed','cancelled','interrupted'))",
            &[],
        )
        .await;
}
/// Whether the database says a table does not exist.
pub fn table_missing(error: &tokio_postgres::Error) -> bool {
    error.code() == Some(&tokio_postgres::error::SqlState::UNDEFINED_TABLE)
}
/// An installer diagnostic with only a category, a well-formed SQLSTATE and
/// bounded table and constraint identifiers.
pub fn short(error: &tokio_postgres::Error) -> String {
    let code = error
        .code()
        .map(tokio_postgres::error::SqlState::code)
        .filter(|code| {
            code.len() == 5
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        });
    let mut text = match code {
        Some(code) => format!("database:{code}"),
        None if error.is_closed() => "database_closed".into(),
        None => "database_error".into(),
    };
    let db = error.as_db_error();
    for (name, value) in [
        ("table", db.and_then(|db| db.table())),
        ("constraint", db.and_then(|db| db.constraint())),
    ] {
        let value = value.filter(|value| {
            value.len() <= 63
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
        if let Some(value) = value {
            text.push_str(&format!(" {name}={value}"));
        }
    }
    text
}
