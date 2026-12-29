//! A request belongs to one staff account, in the company where it was saved.
//! The timer writes to chat. Only the connected app sees the task.
mod operations;
mod sweep;
pub(crate) mod ui;
pub(crate) use operations::{CREATE, DELETE, RESTORE, UPDATE};
pub(crate) use sweep::{Sweep, SERVICE};

use crate::{
    contributions::CHAT_VIEW, working::PROVIDER_CLIENT, AgentAccess, Connection, OAuthError,
};
use bilibi_agent_api::{self as api, invalid};
use bilibi_database::{Change, Error, MutationTransaction};
use bilibi_party_ids::OrganisationId;
use bilibi_schedule::{Frequency, LocalPlan};
use bilibi_tenancy::Scope;
use jiff::Timestamp;
use serde_json::{json, Value};
use std::time::SystemTime;
use tokio_postgres::GenericClient;

const KIND: &str = "agent_standing_request";
const REASON_CHANGED: &str = "The saved request changed.";

async fn company_name(
    client: &(impl GenericClient + Sync),
    tenant: i64,
    company: Option<i64>,
) -> Result<Option<String>, Error> {
    let Some(company) = company else {
        return Ok(None);
    };
    Ok(client
        .query_opt(
            "SELECT name FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
            &[&tenant, &company],
        )
        .await?
        .map(|row| row.get(0)))
}

async fn resume_row_in(
    sql: &(impl GenericClient + Sync),
    tenant: i64,
    id: i64,
    previous_result: &str,
    plan: &LocalPlan,
    zone: &str,
) -> Result<Option<Change>, Error> {
    let Some(next) = bilibi_schedule::next_run(Timestamp::now(), plan, zone).map(SystemTime::from)
    else {
        return Ok(None);
    };
    sql.execute(
        "UPDATE core_agent_standing_requests
         SET paused=false, next_run_at=$3, retry_at=NULL, uncollected_at=NULL, missed_at=NULL,
             last_result=NULL,
             message_id=CASE WHEN EXISTS (
                 SELECT 1 FROM core_agent_chat_messages m
                 WHERE m.tenant_id=$1 AND m.id=core_agent_standing_requests.message_id
                   AND m.status='not_delivered'
             ) THEN NULL ELSE message_id END,
             version=version+1
         WHERE tenant_id=$1 AND id=$2",
        &[&tenant, &id, &next],
    )
    .await?;
    Ok(Some(Change {
        kind: KIND.into(),
        id,
        old: json!({"paused": true, "result": previous_result}),
        new: json!({"paused": false, "result": Value::Null}),
    }))
}

/// Resumes saved requests paused only because `connection` was switched off,
/// scheduling their next upcoming occurrence without replaying missed runs.
pub(crate) async fn resume_for_connection_in(
    sql: &(impl GenericClient + bilibi_tenancy::ProofClient + Sync),
    settings: &bilibi_settings::Settings,
    connection: i64,
    tenant_filter: Option<i64>,
) -> Result<Vec<Change>, Error> {
    let rows = sql
        .query(
            "SELECT id, tenant_id, frequency, at_minute, weekday, monthday, timezone
             FROM core_agent_standing_requests
             WHERE connection_id=$1 AND ($2::bigint IS NULL OR tenant_id=$2)
               AND paused AND last_result='connection_off' AND deleted_at IS NULL
             ORDER BY id FOR UPDATE",
            &[&connection, &tenant_filter],
        )
        .await?;
    let mut changes = Vec::new();
    for row in rows {
        let id: i64 = row.get(0);
        let tenant: i64 = row.get(1);
        if !crate::tenant_switch::is_enabled(sql, settings, tenant).await? {
            sql.execute(
                "UPDATE core_agent_standing_requests
                 SET last_result='tenant_off', version=version+1
                 WHERE tenant_id=$1 AND id=$2",
                &[&tenant, &id],
            )
            .await?;
            changes.push(Change {
                kind: KIND.into(),
                id,
                old: json!({"paused": true, "result": "connection_off"}),
                new: json!({"paused": true, "result": "tenant_off"}),
            });
            continue;
        }
        let Some(frequency) = Frequency::from_key(row.get(2)) else {
            continue;
        };
        let plan = LocalPlan {
            frequency,
            at_minute: row.get(3),
            weekday: row.get(4),
            monthday: row.get(5),
        };
        let zone: String = row.get(6);
        if let Some(change) = resume_row_in(sql, tenant, id, "connection_off", &plan, &zone).await?
        {
            changes.push(change);
        }
    }
    Ok(changes)
}

/// Resumes saved requests in `tenant` paused only because AI Connect was off,
/// or updates their reason when the connection itself is switched off or ended.
pub(crate) async fn resume_for_tenant_in(
    tx: &mut MutationTransaction<'_>,
    tenant: i64,
) -> Result<(), Error> {
    let has_rows = !tx
        .sql()
        .query(
            "SELECT id FROM core_agent_standing_requests
             WHERE tenant_id=$1 AND paused AND last_result='tenant_off' AND deleted_at IS NULL
             FOR UPDATE",
            &[&tenant],
        )
        .await?
        .is_empty();
    if !has_rows {
        return Ok(());
    }
    tx.mutate(move |sql| {
        Box::pin(async move {
            let rows = sql
                .query(
                    "SELECT r.id, r.frequency, r.at_minute, r.weekday, r.monthday, r.timezone,
                            c.revoked_at IS NULL, c.enabled_session_id IS NOT NULL
                     FROM core_agent_standing_requests r
                     JOIN core_agent_connections c ON c.id=r.connection_id
                     WHERE r.tenant_id=$1 AND r.paused AND r.last_result='tenant_off'
                       AND r.deleted_at IS NULL
                     ORDER BY r.id FOR UPDATE OF r",
                    &[&tenant],
                )
                .await?;
            let mut changes = Vec::new();
            for row in rows {
                let id: i64 = row.get(0);
                let live: bool = row.get(6);
                let enabled: bool = row.get(7);
                if !live || !enabled {
                    let next_result = if !live {
                        "connection_revoked"
                    } else {
                        "connection_off"
                    };
                    sql.execute(
                        "UPDATE core_agent_standing_requests
                         SET last_result=$3, version=version+1
                         WHERE tenant_id=$1 AND id=$2",
                        &[&tenant, &id, &next_result],
                    )
                    .await?;
                    changes.push(Change {
                        kind: KIND.into(),
                        id,
                        old: json!({"paused": true, "result": "tenant_off"}),
                        new: json!({"paused": true, "result": next_result}),
                    });
                    continue;
                }
                let Some(frequency) = Frequency::from_key(row.get(1)) else {
                    continue;
                };
                let plan = LocalPlan {
                    frequency,
                    at_minute: row.get(2),
                    weekday: row.get(3),
                    monthday: row.get(4),
                };
                let zone: String = row.get(5);
                if let Some(change) =
                    resume_row_in(sql, tenant, id, "tenant_off", &plan, &zone).await?
                {
                    changes.push(change);
                }
            }
            Ok(((), changes))
        })
    })
    .await
}

async fn authorize(client: &impl GenericClient, scope: &Scope) -> api::Result<()> {
    crate::own_connection_access(scope).map_err(|_| api::Error::Forbidden)?;
    bilibi_authz::authorize_key(client, scope, CHAT_VIEW).await?;
    Ok(())
}

pub(crate) async fn list(
    client: &impl GenericClient,
    scope: &Scope,
    deleted: bool,
    id: Option<i64>,
    page: Option<&bilibi_ui::ListState>,
) -> api::Result<Vec<Value>> {
    authorize(client, scope).await?;
    let limit = page.map(|p| p.page_size as i64);
    let offset = page.map(|p| p.offset() as i64);
    let rows = client
        .query("SELECT r.id,r.version,r.connection_id,r.company_id,r.request_text,r.frequency,r.at_minute,
                r.weekday,r.monthday,r.timezone,r.paused,r.next_run_at,r.last_run_at,
                CASE WHEN r.last_result='queued' THEN COALESCE(m.status, 'expired') ELSE r.last_result END,
                r.conversation_id,m.status,COALESCE(c.display_label,c.agent_id),co.name,r.retry_at
         FROM core_agent_standing_requests r JOIN core_agent_connections c ON c.id=r.connection_id
         LEFT JOIN companies co ON co.tenant_id=r.tenant_id AND co.id=r.company_id AND co.deleted_at IS NULL
         LEFT JOIN core_agent_chat_messages m ON m.id=r.message_id AND m.tenant_id=r.tenant_id
         WHERE r.tenant_id=$1 AND r.user_id=$2 AND (r.deleted_at IS NOT NULL)=$3 AND ($4::bigint IS NULL OR r.id=$4) ORDER BY r.id LIMIT $5 OFFSET $6", &[&scope.tenant(), &scope.user(), &deleted, &id,&limit,&offset])
        .await
        .map_err(Error::from)?;
    Ok(rows.iter().map(|r| {
        let at = |i:usize| r.get::<_,Option<SystemTime>>(i).and_then(crate::confirmations::utc_rfc3339);
        json!({"id":r.get::<_,i64>(0),"version":r.get::<_,i64>(1),
            "connection_id":r.get::<_,i64>(2),"company_id":r.get::<_,Option<i64>>(3),
            "text":r.get::<_,String>(4),"frequency":r.get::<_,String>(5),"at_minute":r.get::<_,i16>(6),
            "weekday":r.get::<_,Option<i16>>(7),"monthday":r.get::<_,Option<i16>>(8),
            "timezone":r.get::<_,String>(9),"paused":r.get::<_,bool>(10),
            "next_run_at":at(11),"retry_at":at(18),"last_run_at":at(12),"last_result":r.get::<_,Option<String>>(13),
            "conversation_id":r.get::<_,Option<String>>(14),"message_status":r.get::<_,Option<String>>(15),
            "app":r.get::<_,String>(16),"company_name":r.get::<_,Option<String>>(17)})
    }).collect())
}

fn eligible(app: &crate::ConnectionSummary) -> bool {
    app.enabled
        && app.revoked_at.is_none()
        && app.working_available
        && app.working_tenant_ai_enabled
        && app.working_in.is_none()
}

/// Whether `connection`, working as `working`, can take a request saved in
/// `company`. The sweep sends on this answer.
async fn works_in(
    access: &AgentAccess,
    client: &(impl GenericClient + Sync),
    connection: &Connection,
    working: &Scope,
    company: Option<i64>,
) -> Result<bool, Error> {
    if connection.client_id == PROVIDER_CLIENT {
        return Ok(company.is_some() && working.current_company().map(|c| c.get()) == company);
    }
    let Some(company) = company else {
        return Ok(true);
    };
    let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
    match access
        .authentication
        .choose_work_company(client, working, company)
        .await
    {
        Ok(chosen) => {
            Ok(chosen.current_company() == Some(company) && chosen.withheld_company().is_none())
        }
        Err(Error::Unauthorized | Error::Forbidden | Error::NotFound) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Whether `app` can run a request saved in `company`: the app choices and
/// saving ask the same company question as the send.
pub(crate) async fn can_run(
    access: &AgentAccess,
    client: &(impl GenericClient + Sync),
    app: &crate::ConnectionSummary,
    company: Option<i64>,
) -> Result<bool, Error> {
    match working(access, client, app).await? {
        Some((connection, working)) => {
            works_in(access, client, &connection, &working, company).await
        }
        None => Ok(false),
    }
}

/// Whether `app` is kept out of `company` only by that company's own sign-in,
/// so the page can say to connect the app again from this session.
pub(crate) async fn needs_company_sign_in(
    access: &AgentAccess,
    client: &(impl GenericClient + bilibi_tenancy::ProofClient),
    app: &crate::ConnectionSummary,
    company: Option<i64>,
) -> Result<bool, Error> {
    let Some(company) = company else {
        return Ok(false);
    };
    let company = OrganisationId::new(company).map_err(|_| Error::Internal)?;
    match working(access, client, app).await? {
        Some((connection, working)) if connection.client_id != PROVIDER_CLIENT => {
            Ok(!bilibi_tenancy::satisfies_sign_in(client, &working, company).await?)
        }
        _ => Ok(false),
    }
}

/// An eligible app's connection and the scope it works in now.
async fn working(
    access: &AgentAccess,
    client: &(impl GenericClient + Sync),
    app: &crate::ConnectionSummary,
) -> Result<Option<(Connection, Scope)>, Error> {
    if !eligible(app) {
        return Ok(None);
    }
    let connection = match access.connection(client, app.id, false).await {
        Ok(connection) => connection,
        Err(OAuthError::Other(error)) => return Err(error),
        Err(_) => return Ok(None),
    };
    match access.working_for_connection(client, &connection).await {
        Ok(working) => Ok(Some((connection, working))),
        Err(OAuthError::Other(error)) => Err(error),
        Err(_) => Ok(None),
    }
}

struct Request {
    id: Option<i64>,
    version: i64,
    connection: i64,
    company: Option<i64>,
    text: String,
    plan: LocalPlan,
    zone: String,
    paused: bool,
}

impl Request {
    async fn parse(
        client: &(impl GenericClient + bilibi_tenancy::ProofClient),
        scope: &Scope,
        input: &Value,
        action: operations::Action,
    ) -> api::Result<Self> {
        authorize(client, scope).await?;
        let previous = if action == operations::Action::Create {
            None
        } else {
            let id = input["id"].as_i64().ok_or(api::Error::NotFound)?;
            let old = list(
                client,
                scope,
                action == operations::Action::Restore,
                Some(id),
                None,
            )
            .await?
            .pop()
            .ok_or(api::Error::NotFound)?;
            if api::version(input)? != old["version"] {
                return Err(api::record_changed(old["version"].clone()));
            }
            Some(old)
        };
        let old = previous.as_ref().unwrap_or(&Value::Null);
        let field = |key: &str| input.get(key).unwrap_or(&old[key]);
        let connection = field("connection_id")
            .as_i64()
            .or_else(|| scope.agent().map(|a| a.connection()))
            .ok_or_else(|| invalid("connection_id", "Choose a connected AI app."))?;
        let paused = field("paused").as_bool().unwrap_or(false);
        let company = if previous.is_some() {
            old["company_id"].as_i64()
        } else {
            api::default_company(scope)?.map(|c| c.get())
        };
        if action == operations::Action::Create || (action == operations::Action::Update && !paused)
        {
            if scope.agent().is_some_and(|a| a.connection() != connection) {
                return Err(invalid(
                    "connection_id",
                    "Save the request from the AI app that will run it.",
                ));
            }
            let access = crate::connections_ops::access()?;
            if !crate::tenant_switch::is_enabled(client, &access.settings, scope.tenant()).await? {
                return Err(api::Error::TenantOff);
            }
            let app = access
                .live_connection_summary_on(client, scope, connection)
                .await
                .map_err(|_| api::Error::Forbidden)?;
            if !can_run(access, client, &app, company).await? {
                let message = if needs_company_sign_in(access, client, &app, company).await? {
                    match company_name(client, scope.tenant(), company).await? {
                        Some(name) => {
                            format!("Sign in through {name} and connect the app again.")
                        }
                        None => {
                            "Connect the app again from a session signed in to the saved company."
                                .into()
                        }
                    }
                } else {
                    "Connect an AI app in the saved company and tenant.".into()
                };
                return Err(invalid("connection_id", message));
            }
        }
        let text = field("text").as_str().unwrap_or_default().trim().to_owned();
        if text.is_empty() || text.chars().count() > 3000 {
            return Err(invalid(
                "text",
                "Write a request of up to 3,000 characters.",
            ));
        }
        let frequency = field("frequency")
            .as_str()
            .and_then(Frequency::from_key)
            .ok_or_else(|| invalid("frequency", "Choose daily, weekly or monthly."))?;
        let number = |key: &str, min: i64, max: i64| {
            field(key)
                .as_i64()
                .filter(|v| (min..=max).contains(v))
                .map(|v| v as i16)
                .ok_or_else(|| invalid(key, format!("Choose a number from {min} to {max}.")))
        };
        let plan = LocalPlan {
            frequency,
            at_minute: number("at_minute", 0, 1439)?,
            weekday: (frequency == Frequency::Weekly)
                .then(|| number("weekday", 1, 7))
                .transpose()?,
            monthday: (frequency == Frequency::Monthly)
                .then(|| number("monthday", 1, 28))
                .transpose()?,
        };
        let zone = match field("timezone").as_str() {
            Some(name) => name.to_owned(),
            None => bilibi_datetime::company_zone(
                client,
                scope,
                company.and_then(|id| OrganisationId::new(id).ok()),
            )
            .await?
            .iana_name()
            .ok_or(Error::Internal)?
            .to_owned(),
        };
        Ok(Self {
            id: old["id"].as_i64(),
            version: old["version"].as_i64().unwrap_or(0),
            connection,
            company,
            text,
            plan,
            zone,
            paused,
        })
    }

    fn next(&self) -> api::Result<SystemTime> {
        bilibi_schedule::next_run(Timestamp::now(), &self.plan, &self.zone)
            .map(SystemTime::from)
            .ok_or_else(|| invalid("timezone", "Choose a time zone such as Asia/Kuala_Lumpur."))
    }

    async fn save(
        self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        action: operations::Action,
    ) -> api::Result<Value> {
        let delete = action == operations::Action::Delete;
        let restore = action == operations::Action::Restore;
        let tenant = scope.tenant();
        let user = scope.user();
        let next = self.next()?;
        let Self {
            id,
            version,
            connection,
            company,
            text,
            plan,
            zone,
            paused,
        } = self;
        let result = tx.mutate(move |sql| {
            Box::pin(async move {
                let mut changes = Vec::new();
                let key = if let Some(id) = id {
                    let row = sql.query_opt(
                        "SELECT message_id FROM core_agent_standing_requests
                         WHERE tenant_id=$1 AND user_id=$2 AND id=$3 AND version=$4
                         AND (deleted_at IS NOT NULL)=$5 FOR UPDATE",
                        &[&tenant, &user, &id, &version, &restore],
                    ).await?.ok_or(Error::Conflict)?;
                    let mut clear_message = false;
                    if let Some(message) = row.get::<_, Option<String>>(0) {
                        let cancelled = sql.query_opt(
                            "UPDATE core_agent_chat_messages
                             SET status='not_delivered', ended_at=now(), failure_reason=$4
                             WHERE tenant_id=$1 AND user_id=$2 AND id=$3 AND scheduled AND status='queued'
                             RETURNING seq",
                            &[&tenant, &user, &message, &REASON_CHANGED],
                        ).await?;
                        if let Some(row) = cancelled {
                            clear_message = true;
                            changes.push(Change {
                                kind: "agent_chat_message".into(),
                                id: row.get(0),
                                old: json!({"status":"queued"}),
                                new: json!({"status":"not_delivered"}),
                            });
                        } else if restore {
                            clear_message = sql
                                .query_opt(
                                    "SELECT 1 FROM core_agent_chat_messages
                                     WHERE tenant_id=$1 AND user_id=$2 AND id=$3
                                       AND scheduled AND status='not_delivered' AND failure_reason=$4",
                                    &[&tenant, &user, &message, &REASON_CHANGED],
                                )
                                .await?
                                .is_some();
                        }
                    }
                    if delete || restore {
                        sql.execute(
                            "UPDATE core_agent_standing_requests
                             SET deleted_at=CASE WHEN $4 THEN now() END, next_run_at=$5, version=version+1,
                                 retry_at=NULL, uncollected_at=NULL, missed_at=NULL,
                                 message_id=CASE WHEN $6 THEN NULL ELSE message_id END,
                                 last_result=CASE WHEN last_result IN ('away','queued','company_unavailable','queue_full')
                                     THEN NULL ELSE last_result END
                             WHERE tenant_id=$1 AND user_id=$2 AND id=$3",
                            &[&tenant, &user, &id, &delete, &next, &clear_message],
                        ).await?;
                    } else {
                        sql.execute(
                            "UPDATE core_agent_standing_requests
                             SET request_text=$4, frequency=$5, at_minute=$6, weekday=$7, monthday=$8,
                                 timezone=$9, paused=$10, next_run_at=$11, version=version+1, retry_at=NULL, uncollected_at=NULL,
                                 missed_at=NULL,
                                 message_id=CASE WHEN $12 THEN NULL ELSE message_id END,
                                 last_result=CASE WHEN last_result IN ('away','queued','company_unavailable','queue_full') OR (NOT $10 AND last_result IN
                                     ('access_lost','tenant_off','connection_off','connection_revoked','conversation_limit'))
                                     THEN NULL ELSE last_result END
                             WHERE tenant_id=$1 AND user_id=$2 AND id=$3",
                            &[&tenant, &user, &id, &text, &plan.frequency.key(), &plan.at_minute,
                              &plan.weekday, &plan.monthday, &zone, &paused, &next, &clear_message],
                        ).await?;
                    }
                    id
                } else {
                    sql.query_one(
                        "INSERT INTO core_agent_standing_requests
                         (tenant_id,user_id,connection_id,company_id,request_text,frequency,
                          at_minute,weekday,monthday,timezone,paused,next_run_at)
                         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) RETURNING id",
                        &[&tenant, &user, &connection, &company, &text, &plan.frequency.key(),
                          &plan.at_minute, &plan.weekday, &plan.monthday, &zone, &paused, &next],
                    ).await?.get(0)
                };
                let new = if delete {
                    Value::Null
                } else {
                    json!({
                        "version":version+1, "connection_id":connection,
                        "paused":paused, "next_run_at":crate::confirmations::utc_rfc3339(next)
                    })
                };
                changes.push(Change {
                    kind: KIND.into(),
                    id: key,
                    old: id.map_or(Value::Null, |_| json!({"version":version})),
                    new: new.clone(),
                });
                Ok((json!({"id":key,"version":version+1,"deleted":delete,"request":new}), changes))
            })
        }).await?;
        Ok(result)
    }
}
