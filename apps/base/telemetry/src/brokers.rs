//! The MQTT brokers a tenant connects. A saved broker that is switched on has
//! a resident reader, kept and released in the same transaction.
use crate::{limits, Telemetry, MANAGE, READER, SECRET_OWNER, VIEW};
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::time::SystemTime;
use tokio_postgres::{GenericClient, Row};

const NAME_MAX: usize = 80;
const HOST_MAX: usize = 255;
const HOST_ID_MAX: usize = 64;
const PASSWORD_MAX: usize = 1024;
pub(crate) const HISTORY_DAYS: i64 = 30;
pub(crate) const HISTORY_DAYS_MAX: i64 = 3_650;

/// Where the listener stands, as a person needs to know it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BrokerStatus {
    Off,
    Connecting,
    Connected,
    /// Connected, and at the limit the code names.
    Limited(String),
    /// The code of what went wrong.
    Failed(String),
}

#[derive(Clone, Debug)]
pub struct Broker {
    pub id: i64,
    pub name: String,
    pub host: String,
    pub port: u16,
    pub tls: bool,
    pub username: String,
    pub has_password: bool,
    pub host_id: String,
    pub history_days: i32,
    pub enabled: bool,
    pub version: i64,
    pub status: BrokerStatus,
    pub last_message_at: Option<SystemTime>,
}

impl Broker {
    /// What audit and agents see: never the password.
    pub(crate) fn facts(&self) -> Value {
        json!({
            "id": self.id, "name": self.name, "host": self.host, "port": self.port,
            "tls": self.tls, "username": self.username, "password_saved": self.has_password,
            "host_id": self.host_id, "history_days": self.history_days,
            "enabled": self.enabled, "version": self.version,
        })
    }
}

/// What a person or an agent filled in. `None` takes the usual value, or for
/// the password keeps the saved one; an empty password removes it.
#[derive(Clone, Debug, Default)]
pub struct BrokerDraft {
    pub name: String,
    pub host: String,
    pub port: Option<i64>,
    pub tls: bool,
    pub username: String,
    pub password: Option<String>,
    pub host_id: Option<String>,
    pub history_days: Option<i64>,
    pub enabled: bool,
}

#[derive(Clone, Debug)]
pub struct FieldError {
    pub field: &'static str,
    pub message: String,
}

/// A save's answer: the broker, or what to correct.
pub type Checked<T> = std::result::Result<T, Vec<FieldError>>;

/// The draft as it will be stored.
struct Clean {
    name: String,
    host: String,
    port: i32,
    tls: bool,
    username: String,
    password: Option<String>,
    remove_password: bool,
    host_id: String,
    history_days: i32,
    enabled: bool,
}

/// The host and port of what a person pasted: `mqtts://broker:8883/` reads as
/// its parts.
fn address(entered: &str) -> (String, Option<bool>, Option<i64>) {
    let mut host = entered.trim();
    let mut tls = None;
    if let Some((scheme, rest)) = host.split_once("://") {
        tls = match scheme.to_ascii_lowercase().as_str() {
            "mqtts" | "ssl" | "tls" => Some(true),
            "mqtt" | "tcp" => Some(false),
            _ => None,
        };
        host = rest;
    }
    host = host.trim_end_matches('/');
    let mut port = None;
    // One colon is `host:port`; more is a bare IPv6 address.
    if let Some((name, number)) = host.rsplit_once(':') {
        if name.ends_with(']') || !name.contains(':') {
            if let Ok(number) = number.parse() {
                host = name;
                port = Some(number);
            }
        }
    }
    (host.to_owned(), tls, port)
}

fn new_host_id() -> Result<String> {
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).map_err(|_| Error::Internal)?;
    Ok(format!("bilibi-{:08x}", u32::from_be_bytes(bytes)))
}

const COLUMNS: &str = "id,name,host,port,tls,username,password_sealed IS NOT NULL,host_id,history_days,enabled,version,connected AND heard_at>now()-interval '45 seconds',last_error,last_message_at";

fn broker(row: &Row) -> Broker {
    let enabled: bool = row.get(9);
    Broker {
        id: row.get(0),
        name: row.get(1),
        host: row.get(2),
        port: row.get::<_, i32>(3) as u16,
        tls: row.get(4),
        username: row.get(5),
        has_password: row.get(6),
        host_id: row.get(7),
        history_days: row.get(8),
        enabled,
        version: row.get(10),
        status: if !enabled {
            BrokerStatus::Off
        } else if row.get::<_, Option<bool>>(11) == Some(true) {
            row.get::<_, Option<String>>(12)
                .map_or(BrokerStatus::Connected, BrokerStatus::Limited)
        } else {
            match row.get::<_, Option<String>>(12) {
                Some(code) if !limits::is_limit(&code) => BrokerStatus::Failed(code),
                _ => BrokerStatus::Connecting,
            }
        },
        last_message_at: row.get(13),
    }
}

async fn find(client: &(impl GenericClient + Sync), tenant: i64, id: i64) -> Result<Broker> {
    client
        .query_opt(&format!("SELECT {COLUMNS} FROM base_telemetry_brokers WHERE tenant_id=$1 AND id=$2 AND removed_at IS NULL"), &[&tenant, &id])
        .await?
        .map(|row| broker(&row))
        .ok_or(Error::NotFound)
}

impl Telemetry {
    pub async fn brokers(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
    ) -> Result<Vec<Broker>> {
        bilibi_authz::authorize_key(client, scope, VIEW).await?;
        Ok(client
            .query(&format!("SELECT {COLUMNS} FROM base_telemetry_brokers WHERE tenant_id=$1 AND removed_at IS NULL ORDER BY lower(name),id LIMIT $2"), &[&scope.tenant(), &limits::BROKERS_LISTED])
            .await?
            .iter()
            .map(broker)
            .collect())
    }

    pub async fn broker(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: i64,
    ) -> Result<Broker> {
        bilibi_authz::authorize_key(client, scope, VIEW).await?;
        find(client, scope.tenant(), id).await
    }

    /// The draft as it would be saved over `current`, or what to correct.
    async fn check(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        current: Option<&Broker>,
        draft: &BrokerDraft,
    ) -> Result<Checked<Clean>> {
        let mut errors = Vec::new();
        let mut wrong = |field, message: &str| {
            errors.push(FieldError {
                field,
                message: message.to_owned(),
            });
        };
        let name = draft.name.trim().to_owned();
        if name.is_empty() || name.chars().count() > NAME_MAX {
            wrong("name", "Use 1 to 80 characters.");
        }
        let (host, scheme_tls, pasted_port) = address(&draft.host);
        if host.is_empty()
            || host.len() > HOST_MAX
            || host.contains(|c: char| c.is_whitespace() || c.is_control() || c == '/' || c == '@')
        {
            wrong("host", "Give the broker's host name or IP address.");
        }
        let tls = scheme_tls.unwrap_or(draft.tls);
        let port = draft
            .port
            .or(pasted_port)
            .unwrap_or(if tls { 8883 } else { 1883 });
        if !(1..=65_535).contains(&port) {
            wrong("port", "Use a number from 1 to 65535.");
        }
        let username = draft.username.trim().to_owned();
        if username.len() > HOST_MAX {
            wrong("username", "Use at most 255 characters.");
        }
        const CONTROL: &str = "Remove line breaks and other control characters.";
        if username.chars().any(char::is_control) {
            wrong("username", CONTROL);
        }
        let secret = draft.password.clone().filter(|value| !value.is_empty());
        if let Some(secret) = &secret {
            if username.is_empty() {
                wrong("username", "A password needs a user name.");
            } else if secret.len() > PASSWORD_MAX {
                wrong("password", "Use at most 1024 characters.");
            } else if secret.chars().any(char::is_control) {
                wrong("password", CONTROL);
            } else if !self.settings.encryption_available() {
                wrong(
                    "password",
                    "This server has no settings key, so it cannot keep a password. Ask your server administrator.",
                );
            }
        }
        // A saved password belongs to the address it was entered for.
        let moved = current.is_some_and(|current| {
            current.has_password
                && (!current.host.eq_ignore_ascii_case(&host)
                    || i64::from(current.port) != port
                    || current.tls != tls)
        });
        if moved && draft.password.is_none() && !username.is_empty() {
            wrong("password", "Enter the password again for the new address.");
        }
        let host_id = match draft.host_id.as_deref().map(str::trim) {
            Some(value) if !value.is_empty() => value.to_owned(),
            _ => match current {
                Some(current) => current.host_id.clone(),
                None => new_host_id()?,
            },
        };
        if host_id.len() > HOST_ID_MAX
            || host_id.contains(|c: char| {
                c.is_whitespace() || c.is_control() || matches!(c, '/' | '+' | '#')
            })
        {
            wrong(
                "host_id",
                "Use up to 64 characters without spaces, /, + or #.",
            );
        }
        let history_days = draft.history_days.unwrap_or(HISTORY_DAYS);
        if !(1..=HISTORY_DAYS_MAX).contains(&history_days) {
            wrong("history_days", "Use a number from 1 to 3650.");
        }
        let except = current.map_or(0, |current| current.id);
        if client
            .query_opt("SELECT id FROM base_telemetry_brokers WHERE tenant_id=$1 AND lower(name)=lower($2) AND removed_at IS NULL AND id<>$3", &[&scope.tenant(), &name, &except])
            .await?
            .is_some()
        {
            wrong("name", "Another broker has this name.");
        }
        if current.is_none() {
            let count: i64 = client
                .query_one("SELECT count(*) FROM base_telemetry_brokers WHERE tenant_id=$1 AND removed_at IS NULL", &[&scope.tenant()])
                .await?
                .get(0);
            let most = limits::brokers(&self.settings, client).await?;
            if count >= most {
                wrong(
                    "name",
                    &format!("{most} brokers is the most. Delete one, or ask your administrator to raise the limit."),
                );
            }
        }
        Ok(if errors.is_empty() {
            Ok(Clean {
                name,
                host,
                port: port as i32,
                tls,
                username,
                password: secret,
                remove_password: draft.password.as_deref() == Some(""),
                host_id,
                history_days: history_days as i32,
                enabled: draft.enabled,
            })
        } else {
            Err(errors)
        })
    }

    /// What saving `draft` would do, without writing: for a review. `id` is
    /// the broker it changes, with the version that was read.
    pub(crate) async fn preview(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        id: Option<(i64, i64)>,
        draft: &BrokerDraft,
    ) -> Result<Checked<(Option<Broker>, Value)>> {
        bilibi_authz::authorize_key(client, scope, MANAGE).await?;
        let current = match id {
            Some((id, version)) => {
                let current = find(client, scope.tenant(), id).await?;
                if current.version != version {
                    return Err(Error::Conflict);
                }
                Some(current)
            }
            None => None,
        };
        Ok(self
            .check(client, scope, current.as_ref(), draft)
            .await?
            .map(|clean| {
                let after = json!({
                    "name": clean.name, "host": clean.host, "port": clean.port, "tls": clean.tls,
                    "username": clean.username, "history_days": clean.history_days,
                    "enabled": clean.enabled,
                });
                (current, after)
            }))
    }

    /// The draft of a saved broker, to change one part of it.
    pub(crate) fn draft(broker: &Broker) -> BrokerDraft {
        BrokerDraft {
            name: broker.name.clone(),
            host: broker.host.clone(),
            port: Some(i64::from(broker.port)),
            tls: broker.tls,
            username: broker.username.clone(),
            password: None,
            host_id: Some(broker.host_id.clone()),
            history_days: Some(i64::from(broker.history_days)),
            enabled: broker.enabled,
        }
    }

    pub async fn create(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        draft: &BrokerDraft,
    ) -> Result<Checked<Broker>> {
        bilibi_authz::authorize_key(tx.sql(), scope, MANAGE).await?;
        // Two adds at once must not both pass the broker limit.
        tx.sql()
            .execute(
                "SELECT pg_advisory_xact_lock(hashtextextended('base/telemetry.brokers',$1))",
                &[&scope.tenant()],
            )
            .await?;
        let clean = match self.check(tx.sql(), scope, None, draft).await? {
            Ok(clean) => clean,
            Err(errors) => return Ok(Err(errors)),
        };
        let (tenant, settings) = (scope.tenant(), self.settings.clone());
        let created = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    let id: i64 = sql
                        .query_one("INSERT INTO base_telemetry_brokers(tenant_id,name,host,port,tls,username,host_id,history_days,enabled) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING id", &[&tenant, &clean.name, &clean.host, &clean.port, &clean.tls, &clean.username, &clean.host_id, &clean.history_days, &clean.enabled])
                        .await?
                        .get(0);
                    if let Some(password) = clean.password {
                        // Sealed to this record, so it follows the id.
                        let sealed = settings
                            .seal_owned(SECRET_OWNER, tenant, id, &Value::String(password))
                            .map_err(|_| Error::Internal)?;
                        sql.execute("UPDATE base_telemetry_brokers SET password_sealed=$3 WHERE tenant_id=$1 AND id=$2", &[&tenant, &id, &sealed]).await?;
                    }
                    let created = find(sql, tenant, id).await?;
                    let change = Change {
                        kind: "base/telemetry.broker".into(),
                        id,
                        old: Value::Null,
                        new: created.facts(),
                    };
                    Ok((created, vec![change]))
                })
            })
            .await?;
        if created.enabled {
            self.residents
                .keep(tx, scope, READER, &created.id.to_string())
                .await?;
        }
        self.notify_after_commit(tx, tenant);
        Ok(Ok(created))
    }

    pub async fn update(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
        draft: &BrokerDraft,
    ) -> Result<Checked<Broker>> {
        bilibi_authz::authorize_key(tx.sql(), scope, MANAGE).await?;
        let tenant = scope.tenant();
        tx.sql()
            .query_opt(
                "SELECT id FROM base_telemetry_brokers WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
                &[&tenant, &id],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let before = find(tx.sql(), tenant, id).await?;
        if before.version != version {
            return Err(Error::Conflict);
        }
        let clean = match self.check(tx.sql(), scope, Some(&before), draft).await? {
            Ok(clean) => clean,
            Err(errors) => return Ok(Err(errors)),
        };
        let sealed = match &clean.password {
            Some(password) => Some(
                self.settings
                    .seal_owned(SECRET_OWNER, tenant, id, &Value::String(password.clone()))
                    .map_err(|_| Error::Internal)?,
            ),
            None => None,
        };
        let old = before.facts();
        let password_changed = sealed.is_some();
        let after = tx
            .mutate(move |sql| {
                Box::pin(async move {
                    // No user name means no password.
                    sql.execute("UPDATE base_telemetry_brokers SET name=$3,host=$4,port=$5,tls=$6,username=$7,password_sealed=CASE WHEN $7='' OR $12 THEN NULL ELSE COALESCE($8,password_sealed) END,host_id=$9,history_days=$10,enabled=$11,version=version+1,connected=false,last_error=NULL,updated_at=now() WHERE tenant_id=$1 AND id=$2", &[&tenant, &id, &clean.name, &clean.host, &clean.port, &clean.tls, &clean.username, &sealed, &clean.host_id, &clean.history_days, &clean.enabled, &clean.remove_password]).await?;
                    let after = find(sql, tenant, id).await?;
                    let mut new = after.facts();
                    if password_changed {
                        new["password_changed"] = Value::Bool(true);
                    }
                    let change = Change {
                        kind: "base/telemetry.broker".into(),
                        id,
                        old,
                        new,
                    };
                    Ok((after, vec![change]))
                })
            })
            .await?;
        // Start over with the saved settings, at once even after failures.
        let key = id.to_string();
        self.residents.release(tx, scope, READER, &key).await?;
        if after.enabled {
            self.residents.keep(tx, scope, READER, &key).await?;
        }
        self.notify_after_commit(tx, tenant);
        Ok(Ok(after))
    }

    /// Number of machines recorded for `broker_id` in the caller's tenant.
    pub(crate) async fn broker_machine_count(
        &self,
        client: &(impl GenericClient + Sync),
        scope: &Scope,
        broker_id: i64,
    ) -> Result<i64> {
        let count: i64 = client
            .query_one(
                "SELECT count(*) FROM base_telemetry_machines WHERE tenant_id=$1 AND broker_id=$2",
                &[&scope.tenant(), &broker_id],
            )
            .await?
            .get(0);
        Ok(count)
    }

    /// Removes a broker with its machines and history. It leaves every list at
    /// once; the listener deletes the rows in batches and then stops.
    pub async fn remove(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        id: i64,
        version: i64,
    ) -> Result<()> {
        bilibi_authz::authorize_key(tx.sql(), scope, MANAGE).await?;
        let tenant = scope.tenant();
        tx.sql()
            .query_opt(
                "SELECT id FROM base_telemetry_brokers WHERE tenant_id=$1 AND id=$2 FOR UPDATE",
                &[&tenant, &id],
            )
            .await?
            .ok_or(Error::NotFound)?;
        let before = find(tx.sql(), tenant, id).await?;
        if before.version != version {
            return Err(Error::Conflict);
        }
        scope.confirm_deletion(&before.name)?;
        let old = before.facts();
        tx.mutate(move |sql| {
            Box::pin(async move {
                sql.execute("UPDATE base_telemetry_brokers SET removed_at=now(),enabled=false,version=version+1,updated_at=now() WHERE tenant_id=$1 AND id=$2", &[&tenant, &id]).await?;
                let change = Change {
                    kind: "base/telemetry.broker".into(),
                    id,
                    old,
                    new: Value::Null,
                };
                Ok(((), vec![change]))
            })
        })
        .await?;
        let key = id.to_string();
        self.residents.release(tx, scope, READER, &key).await?;
        self.residents.keep(tx, scope, READER, &key).await?;
        self.notify_after_commit(tx, tenant);
        Ok(())
    }
}
