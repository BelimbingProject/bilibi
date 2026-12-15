//! Bounded, non-blocking diagnostics from static server log templates.
use crate::{recorder::Recorder, MANAGE};
use bilibi_database::{Change, Db, Error, MutationTransaction, Result};
use bilibi_module_registry::{LogEvent, LogLevel};
use bilibi_tenancy::Scope;
use futures_util::FutureExt;
use serde_json::json;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::{broadcast, mpsc, watch},
    time::timeout,
};
use tokio_postgres::GenericClient;

pub const KEEP_DAYS: &str = "diagnostics.keep_days";
pub const ROW_LIMIT: usize = 100;
const PROVIDER_TIMEOUT: Duration = Duration::from_millis(750);

/// Summary of retained recorded server diagnostics removed by a clear operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cleared {
    pub groups: i64,
    pub errors: i64,
    pub warnings: i64,
}

/// The stored sentence. A detail is appended after normalisation so the names
/// in it survive; the template itself stays free of interpolated values.
fn recorded(template: &str, detail: &str) -> String {
    let message = normalized(template);
    let detail = bilibi_module_registry::log_detail(detail);
    if detail.is_empty() {
        message
    } else {
        format!("{message} ({detail})")
    }
}

fn normalized(template: &str) -> String {
    let template = template
        .strip_prefix("error: ")
        .or_else(|| template.strip_prefix("warning: "))
        .unwrap_or(template);
    let mut text = String::new();
    let mut closing = None;
    for ch in template.chars() {
        if let Some(end) = closing {
            if ch == end {
                closing = None;
            }
            continue;
        }
        match ch {
            '{' => closing = Some('}'),
            '"' | '\x27' | '`' => closing = Some(ch),
            '0'..='9' => {}
            _ => text.push(ch),
        }
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let text = text.trim_matches(|ch: char| !ch.is_alphanumeric() && ch != '.');
    if text.is_empty() {
        "A server operation reported a problem.".to_owned()
    } else {
        text.to_owned()
    }
}

pub(crate) struct Ingress {
    sender: mpsc::Sender<LogEvent>,
    receiver: Mutex<Option<mpsc::Receiver<LogEvent>>>,
}
impl Ingress {
    pub(crate) fn new() -> Self {
        let (sender, receiver) = mpsc::channel(1000);
        Self {
            sender,
            receiver: Mutex::new(Some(receiver)),
        }
    }
    pub(crate) fn take(&self) -> Result<mpsc::Receiver<LogEvent>> {
        self.receiver
            .lock()
            .map_err(|_| Error::Internal)?
            .take()
            .ok_or(Error::Invalid)
    }
}
impl Recorder {
    pub fn capture_server_logs(&self) {
        let sender = self.diagnostics.sender.clone();
        bilibi_module_registry::install_log_sink(move |item| {
            let _ = sender.try_send(item);
        });
    }

    pub(crate) async fn write_diagnostics(
        self: Arc<Self>,
        pool: bilibi_database_pool::Pool,
        mut receiver: mpsc::Receiver<LogEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|stopping| *stopping) => {}
            _ = async {
                while let Some(item) = receiver.recv().await {
                    let _ = timeout(Duration::from_secs(5), self.save_diagnostic(&pool.open(), item)).await;
                }
            } => {}
        }
        receiver.close();
        let _ = timeout(Duration::from_secs(5), async {
            while let Some(item) = receiver.recv().await {
                let _ = self.save_diagnostic(&pool.open(), item).await;
            }
        })
        .await;
    }
    async fn save_diagnostic(&self, db: &Db, item: LogEvent) -> Result<()> {
        let severity = match item.level {
            LogLevel::Warning => "warning",
            LogLevel::Error => "error",
        };
        let source = item.source;
        let message = recorded(item.template, &item.detail);
        let client = db.get().await?;
        let keep = keep_days(&self.settings, &**client).await?;
        client
            .execute(
                "DELETE FROM base_perf_diagnostics WHERE last_seen < now() - $1::bigint * interval '1 day'",
                &[&keep],
            )
            .await?;
        client.execute("INSERT INTO base_perf_diagnostics (severity, source, kind, message, count, first_seen, last_seen) VALUES ($1, $2, $3, $4, 1, now(), now()) ON CONFLICT (severity, source, kind) DO UPDATE SET message = excluded.message, count = base_perf_diagnostics.count + 1, last_seen = excluded.last_seen", &[&severity, &source, &message, &message]).await?;
        Ok(())
    }

    pub fn subscribe_diagnostics(&self) -> broadcast::Receiver<bilibi_ui::page::Change> {
        self.diagnostics_changes.subscribe()
    }

    pub async fn read_recorded_diagnostics(
        &self,
        client: &(impl GenericClient + Sync),
    ) -> Result<Vec<Row>> {
        read_recorded_rows(client, &self.settings).await
    }

    pub async fn has_recorded_diagnostics(
        &self,
        client: &(impl GenericClient + Sync),
    ) -> Result<bool> {
        let keep = keep_days(&self.settings, client).await?;
        let row = client
            .query_one(
                "SELECT EXISTS(SELECT 1 FROM base_perf_diagnostics WHERE last_seen >= now() - $1::bigint * interval '1 day')",
                &[&keep],
            )
            .await?;
        Ok(row.get(0))
    }

    /// Reads all diagnostic providers in parallel with bounded child units (ADR 38).
    pub async fn list_diagnostics(
        &self,
        db: &mut Db,
        providers: &[&'static Provider],
    ) -> (Vec<Row>, bool) {
        let mut rows = Vec::new();
        let mut unavailable = false;
        let settings = self.settings.clone();
        let reads = db
            .parallel(
                providers.to_vec(),
                4,
                tokio::time::Instant::now() + PROVIDER_TIMEOUT,
                move |db, provider| {
                    let settings = settings.clone();
                    Box::pin(async move {
                        let result = std::panic::AssertUnwindSafe((provider.read)(db, &settings))
                            .catch_unwind()
                            .await;
                        if result.is_err() {
                            db.discard();
                        }
                        result
                    })
                },
            )
            .await;
        let reads = reads.unwrap_or_default();
        unavailable |= reads.len() != providers.len();
        for result in reads {
            match result {
                Ok(Ok(found)) => rows.extend(found),
                _ => unavailable = true,
            }
        }
        sort_rows(&mut rows);
        (rows, unavailable)
    }

    /// Clears one recorded server diagnostic group inside the caller's mutation
    /// transaction and notifies subscribed live diagnostics views after commit.
    pub async fn clear_diagnostic_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        severity: &str,
        source: &str,
        kind: &str,
    ) -> Result<Cleared> {
        bilibi_authz::authorize_operator(tx.sql(), scope, MANAGE).await?;
        let keep = keep_days(&self.settings, tx.sql()).await?;
        let severity = severity.to_owned();
        let source = source.to_owned();
        let kind = kind.to_owned();
        let cleared = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let deleted = sql
                        .query(
                            "DELETE FROM base_perf_diagnostics \
                             WHERE severity = $1 AND source = $2 AND kind = $3 \
                             RETURNING severity, count, (last_seen >= now() - $4::bigint * interval '1 day') AS visible",
                            &[&severity, &source, &kind, &keep],
                        )
                        .await?;
                    let mut groups = 0i64;
                    let mut errors = 0i64;
                    let mut warnings = 0i64;
                    for row in deleted {
                        if !row.get::<_, bool>(2) {
                            continue;
                        }
                        groups += 1;
                        let count: i64 = row.get(1);
                        if row.get::<_, &str>(0) == "error" {
                            errors += count;
                        } else {
                            warnings += count;
                        }
                    }
                    let summary = Cleared {
                        groups,
                        errors,
                        warnings,
                    };
                    let change = Change {
                        kind: "base/perf.diagnostics".into(),
                        id: 1,
                        old: json!({
                            "severity": severity,
                            "source": source,
                            "kind": kind,
                            "groups": summary.groups,
                            "errors": summary.errors,
                            "warnings": summary.warnings,
                        }),
                        new: json!({
                            "groups": 0,
                            "errors": 0,
                            "warnings": 0,
                        }),
                    };
                    Ok((summary, vec![change]))
                })
            })
            .await?;
        let changes = self.diagnostics_changes.clone();
        let tenant = scope.tenant();
        tx.after_commit(move || {
            let _ = changes.send(bilibi_ui::page::Change { tenant, user: None });
        });
        Ok(cleared)
    }

    /// Clears recorded server diagnostics inside the caller's mutation transaction
    /// and notifies subscribed live diagnostics views after commit.
    pub async fn clear_diagnostics_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
    ) -> Result<Cleared> {
        bilibi_authz::authorize_operator(tx.sql(), scope, MANAGE).await?;
        let keep = keep_days(&self.settings, tx.sql()).await?;
        let cleared = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let deleted = sql
                        .query(
                            "DELETE FROM base_perf_diagnostics \
                             RETURNING severity, count, (last_seen >= now() - $1::bigint * interval '1 day') AS visible",
                            &[&keep],
                        )
                        .await?;
                    let mut groups = 0i64;
                    let mut errors = 0i64;
                    let mut warnings = 0i64;
                    for row in deleted {
                        if !row.get::<_, bool>(2) {
                            continue;
                        }
                        groups += 1;
                        let count: i64 = row.get(1);
                        if row.get::<_, &str>(0) == "error" {
                            errors += count;
                        } else {
                            warnings += count;
                        }
                    }
                    let summary = Cleared {
                        groups,
                        errors,
                        warnings,
                    };
                    let change = Change {
                        kind: "base/perf.diagnostics".into(),
                        id: 1,
                        old: json!({
                            "groups": summary.groups,
                            "errors": summary.errors,
                            "warnings": summary.warnings,
                        }),
                        new: json!({
                            "groups": 0,
                            "errors": 0,
                            "warnings": 0,
                        }),
                    };
                    Ok((summary, vec![change]))
                })
            })
            .await?;
        let changes = self.diagnostics_changes.clone();
        let tenant = scope.tenant();
        tx.after_commit(move || {
            let _ = changes.send(bilibi_ui::page::Change { tenant, user: None });
        });
        Ok(cleared)
    }
}

fn sort_rows(rows: &mut [Row]) {
    rows.sort_by_key(|r| (r.severity != "error", std::cmp::Reverse(r.last_seen)));
}

async fn keep_days(
    settings: &bilibi_settings::Settings,
    client: &(impl GenericClient + Sync),
) -> Result<i64> {
    settings
        .get_global(client, KEEP_DAYS)
        .await?
        .as_i64()
        .filter(|n| (1..=3650).contains(n))
        .ok_or(Error::Invalid)
}

async fn read_recorded_rows(
    client: &(impl GenericClient + Sync),
    settings: &bilibi_settings::Settings,
) -> Result<Vec<Row>> {
    let keep = keep_days(settings, client).await?;
    let rows = client
        .query(
            "SELECT severity, source, kind, message, count, first_seen, last_seen \
             FROM base_perf_diagnostics \
             WHERE last_seen >= now() - $1::bigint * interval '1 day' \
             ORDER BY last_seen DESC",
            &[&keep],
        )
        .await?;
    let mut rows: Vec<Row> = rows
        .iter()
        .map(|r| Row {
            severity: r.get(0),
            source: r.get(1),
            kind: Some(r.get(2)),
            message: r.get(3),
            count: r.get(4),
            first_seen: r.get(5),
            last_seen: r.get(6),
        })
        .collect();
    sort_rows(&mut rows);
    Ok(rows)
}

/// A safe, installation-wide fact supplied by a diagnostics provider.
#[derive(Clone, Debug)]
pub struct Row {
    pub severity: String,
    pub source: String,
    pub kind: Option<String>,
    pub message: String,
    pub count: i64,
    pub first_seen: std::time::SystemTime,
    pub last_seen: std::time::SystemTime,
}
impl Row {
    pub fn first_seen_rfc3339(&self) -> Result<String> {
        jiff::Timestamp::try_from(self.first_seen)
            .map(|t| t.to_string())
            .map_err(|_| Error::Internal)
    }
    pub fn last_seen_rfc3339(&self) -> Result<String> {
        jiff::Timestamp::try_from(self.last_seen)
            .map(|t| t.to_string())
            .map_err(|_| Error::Internal)
    }
}
pub type ReadFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<Row>>> + Send + 'a>>;
/// Providers return bounded, non-sensitive facts; the caller checks operator access.
pub struct Provider {
    pub read: for<'a> fn(&'a bilibi_database::Db, &'a bilibi_settings::Settings) -> ReadFuture<'a>,
}
pub const PROVIDERS: &str = "base/perf.diagnostic_providers";
inventory::submit! { bilibi_module_registry::Consumer::new::<Provider>(PROVIDERS, "base/perf", |_| Ok(())) }
inventory::submit! { bilibi_module_registry::Contribution::new(PROVIDERS, "base/perf.errors", bilibi_module_registry::Provenance { module: "base/perf", source: file!(), line: line!() }, &Provider { read: read_errors }) }
fn read_errors<'a>(
    db: &'a bilibi_database::Db,
    settings: &'a bilibi_settings::Settings,
) -> ReadFuture<'a> {
    Box::pin(async move {
        let client = db.get().await?;
        read_recorded_rows(&**client, settings).await
    })
}
