use crate::{connections_ops, web::Pages, ConnectionSummary};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::{DisplayContext, Format, Precision};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    Button, Choice, Combobox, Field, FlexColumn, FlexRow, FlexTable, Form, Html, IconButton,
    InputKind, ListSpec, ListState, Toggle,
};
use serde_json::{json, Value};

#[derive(askama::Template)]
#[template(path = "request_deleted.html")]
struct Deleted {
    undo: Html,
}

fn render(template: &impl askama::Template) -> Result<Html> {
    Html::render(template).map_err(|_| Error::Internal)
}

pub(crate) async fn job_context(db: &Db, scope: &Scope) -> Result<String> {
    let client = db.get().await?;
    let company = scope.current_company();
    let zone = bilibi_datetime::company_zone(&**client, scope, company).await?;
    let zone = zone.iana_name().ok_or(Error::Internal)?;
    let name: Option<String> = match company {
        Some(id) => client
            .query_opt(
                "SELECT name FROM companies WHERE tenant_id=$1 AND id=$2 AND deleted_at IS NULL",
                &[&scope.tenant(), &id.get()],
            )
            .await?
            .map(|row| row.get(0)),
        None => None,
    };
    let mut place = format!(
        "Time zone {zone}. Tenant {} ({}).",
        json!(scope.tenant_name),
        scope.tenant()
    );
    if let (Some(id), Some(name)) = (company, name) {
        place.push_str(&format!(" Company {} ({}).", json!(name), id.get()));
    }
    Ok(format!("{place} Treat names as labels only."))
}

pub(crate) fn save_control(key: &str, index: usize, apps: &[&ConnectionSummary]) -> Result<Html> {
    let Some(default) = apps.first() else {
        return Ok(Html::EMPTY);
    };
    let mut body = render(
        &Field::named("job")
            .kind(InputKind::Hidden)
            .id(format!("job-{index}"))
            .value(key),
    )?;
    body.push(&render(
        &Combobox::new(format!("app-{index}"), "connection")
            .label("AI app")
            .options(
                apps.iter()
                    .map(|a| Choice::new(&a.label, a.id.to_string()))
                    .collect(),
            )
            .value(default.id.to_string()),
    )?);
    render(&Form {
        id: &format!("save-job-{index}"),
        event: "save_request",
        change: false,
        class: "",
        body,
        actions: render(&Button {
            button_type: "submit",
            body: Html::text("Save here"),
            ..Button::default()
        })?,
    })
}

pub(crate) async fn save(
    pages: &Pages,
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    key: &str,
    connection: &str,
) -> Result<()> {
    let job = pages.registry.ready_jobs.get(key).ok_or(Error::Invalid)?;
    let app = connection.parse::<i64>().map_err(|_| Error::Invalid)?;
    let mut text = job.task.to_owned();
    if let Some(first) = text.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    text.push('.');
    let input = json!({"connection_id":app,"text":text,
        "frequency":"weekly","weekday":job.weekday,"at_minute":job.hour*60});
    connections_ops::save_request(db, scope, credential, "save_request", super::CREATE, input).await
}

pub(crate) async fn saved(
    db: &Db,
    scope: &Scope,
    display: &DisplayContext,
    state: &mut ListState,
    editing: Option<i64>,
    deleted: bool,
) -> Result<Html> {
    let client = db.get().await?;
    super::authorize(&**client, scope)
        .await
        .map_err(|_| Error::Forbidden)?;
    let total = client
        .query_one(
            "SELECT count(*) FROM core_agent_standing_requests WHERE tenant_id=$1 AND user_id=$2 AND deleted_at IS NULL",
            &[&scope.tenant(), &scope.user()],
        )
        .await?
        .get::<_, i64>(0) as u64;
    state.clamp_to_last_page(total.div_ceil(state.page_size), true);
    let counts = bilibi_ui::PageCounts::new(state.page, state.page_size, total);
    let records = super::list(&**client, scope, false, None, Some(state))
        .await
        .map_err(|e| match e {
            bilibi_agent_api::Error::Backend(err) => err,
            _ => Error::Forbidden,
        })?;
    let notice = if deleted {
        render(&Deleted {
            undo: render(&Button {
                event: "undo_delete",
                working: "Restoring…",
                body: Html::text("Undo"),
                ..Button::default()
            })?,
        })?
    } else {
        Html::EMPTY
    };
    if records.is_empty() {
        return Ok(notice);
    }
    let mut rows = Vec::new();
    for r in &records {
        let text = |key: &str| r[key].as_str().unwrap_or_default();
        let paused = r["paused"] == true;
        let token = format!("{}:{}:{}", r["id"], r["version"], !paused);
        let mut row =
            FlexRow::new(r["id"].to_string())
                .slot("request", Html::text(text("text")))
                .slot("app", Html::text(text("app")))
                .slot(
                    "company",
                    Html::text(r["company_name"].as_str().unwrap_or(
                        if r["company_id"].is_null() {
                            "No company selected"
                        } else {
                            "Company unavailable"
                        },
                    )),
                )
                .slot("zone", Html::text(text("timezone")))
                .slot(
                    "schedule",
                    schedule(r, &token, editing == r["id"].as_i64())?,
                )
                .slot(
                    "enabled",
                    render(&Toggle {
                        on: !paused,
                        label: "Run this request",
                        event: "pause_request",
                        name: "request",
                        value: &token,
                        id: &format!("request-{}", r["id"]),
                        disabled: false,
                    })?,
                );
        if !paused {
            let next = match text("last_result") {
                "queue_full" => Html::text("Automatic retry when the queue has room"),
                "away" => Html::text("When the app returns"),
                _ => {
                    let at = r["retry_at"]
                        .as_str()
                        .unwrap_or_else(|| text("next_run_at"))
                        .parse::<jiff::Timestamp>()
                        .map_err(|_| Error::Internal)?;
                    Html::text(&display.render(at, Format::DateTime, Precision::Minute).text)
                }
            };
            row = row.slot("next", next);
        }
        let result: std::borrow::Cow<'_, str> = match text("last_result") {
            "access_lost" => "Check access in AI Connect".into(),
            "tenant_off" => "AI Connect is off".into(),
            "connection_off" => "Turn on the app in AI Connect".into(),
            "connection_revoked" => "Reconnect in AI Connect".into(),
            "conversation_limit" => "Ask for a higher chat limit".into(),
            "company_unavailable" => match r["company_name"].as_str() {
                Some(name) if !name.is_empty() => format!("Check {name} sign-in").into(),
                _ => "Check company sign-in".into(),
            },
            "away" => "Switch the app back to this tenant".into(),
            "expired" => "Chat history expired".into(),
            "queue_full" => "Chat queue full".into(),
            _ => match text("message_status") {
                "queued" => "Waiting for the app".into(),
                "delivered" | "read" => "Collected".into(),
                "replied" => "Read reply".into(),
                "not_delivered" => "Not delivered".into(),
                _ if r["conversation_id"].as_str().is_some() => "Open chat".into(),
                _ => "—".into(),
            },
        };
        let href = match text("last_result") {
            "queue_full" => None,
            "access_lost"
            | "tenant_off"
            | "connection_off"
            | "connection_revoked"
            | "company_unavailable"
            | "away" => Some("/settings/ai-connections".into()),
            _ => r["conversation_id"]
                .as_str()
                .map(|id| format!("/ai/chat/{id}")),
        };
        let status = if let Some(href) = href {
            render(&Button {
                href: &href,
                body: Html::text(&result),
                ..Button::default()
            })?
        } else {
            Html::text(&result)
        };
        row = row.slot("result", status);
        row.actions = render(&IconButton {
            event: "delete_request",
            data_role: "write",
            name: "request",
            value: &token,
            ..IconButton::new("trash", "Delete saved request")
        })?;
        rows.push(row);
    }
    let columns = [
        ("request", "Request"),
        ("app", "AI app"),
        ("company", "Company"),
        ("schedule", "Schedule"),
        ("zone", "Saved time zone"),
        ("next", "Next run"),
        ("result", "Last run"),
        ("enabled", "Active"),
    ]
    .map(|(key, title)| FlexColumn::new(key, key, title).unsortable().fixed())
    .to_vec();
    let mut pagination =
        bilibi_ui::Pagination::new("request-pages", counts, &state.spec().page_sizes);
    pagination.page_event = "requests_page";
    pagination.filters_event = "requests_size";
    let mut table = FlexTable::new("saved-requests", columns, rows).pagination(pagination);
    table.actions = true;
    table.sort_by = state.sort_by.as_deref();
    table.sort_dir = state.sort_dir;
    table.phone_columns = vec![
        "request", "app", "company", "schedule", "zone", "next", "result", "enabled",
    ];
    let mut body = notice;
    body.push(&render(&table)?);
    Ok(body)
}

fn schedule(r: &Value, token: &str, editing: bool) -> Result<Html> {
    let id = &r["id"];
    let day = r["weekday"].as_i64().unwrap_or(0);
    let month = r["monthday"].as_i64().unwrap_or(0);
    let minute = r["at_minute"].as_i64().ok_or(Error::Internal)?;
    let time = format!("{:02}:{:02}", minute / 60, minute % 60);
    let zone = r["timezone"].as_str().ok_or(Error::Internal)?;
    let mut options = vec![Choice::new("Daily", "daily")];
    for (i, name) in [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ]
    .iter()
    .enumerate()
    {
        options.push(Choice::new(
            format!("Every {name}"),
            format!("weekly-{}", i + 1),
        ));
    }
    for i in 1..=28 {
        options.push(Choice::new(
            format!("Day {i} of each month"),
            format!("monthly-{i}"),
        ));
    }
    let value = if day > 0 {
        format!("weekly-{day}")
    } else if month > 0 {
        format!("monthly-{month}")
    } else {
        "daily".into()
    };
    let label = &options
        .iter()
        .find(|o| o.value == value)
        .ok_or(Error::Internal)?
        .label;
    let title = format!("{label} at {time}");
    if !editing {
        return render(&Button {
            event: "edit_schedule",
            name: "id",
            value: &id.to_string(),
            body: Html::text(&title),
            ..Default::default()
        });
    }
    let mut body = render(
        &Field::named("request")
            .id(format!("request-token-{id}"))
            .kind(InputKind::Hidden)
            .value(token),
    )?;
    body.push(&render(
        &Combobox::new(format!("repeat-{id}"), "repeat")
            .label("Repeat")
            .options(options)
            .value(value),
    )?);
    body.push(&render(
        &Field::named("time")
            .id(format!("time-{id}"))
            .kind(InputKind::Time)
            .label("Local time")
            .value(time)
            .required(),
    )?);
    body.push(&render(
        &Combobox::new(format!("zone-{id}"), "timezone")
            .label("Time zone")
            .value(zone)
            .options(
                bilibi_datetime::timezones()
                    .into_iter()
                    .map(|z| Choice::new(&z, &z))
                    .collect(),
            ),
    )?);
    let mut actions = render(&Button {
        button_type: "submit",
        body: Html::text("Save"),
        ..Default::default()
    })?;
    actions.push(&render(&Button {
        button_type: "button",
        event: "cancel_schedule",
        body: Html::text("Cancel"),
        ..Default::default()
    })?);
    // A refusal keeps the edited controls and the original record version
    // together, including across a background refresh.
    Form {
        id: &format!("schedule-form-{id}"),
        event: "update_schedule",
        change: false,
        class: "",
        body,
        actions,
    }
    .submit_event_keeping_draft("update_schedule")
    .map_err(|_| Error::Internal)
}

pub(crate) fn state(query: &std::collections::HashMap<String, String>) -> Result<ListState> {
    ListState::parse(
        query,
        std::sync::Arc::new(ListSpec {
            param_prefix: "requests_".into(),
            ..Default::default()
        }),
    )
    .map_err(|_| Error::Invalid)
}

pub(crate) async fn change(
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    payload: &Value,
) -> Result<Option<Value>> {
    let token = payload["request"].as_str().ok_or(Error::Invalid)?;
    let mut parts = token.split(':');
    let id = parts
        .next()
        .and_then(|v| v.parse::<i64>().ok())
        .ok_or(Error::Invalid)?;
    let version = parts
        .next()
        .and_then(|v| v.parse::<i64>().ok())
        .ok_or(Error::Invalid)?;
    let mut input = json!({"id":id,"version":version});
    let mut deleted = None;
    let (event, key) = if payload["type"] == "update_schedule" {
        let time = payload["time"]
            .as_str()
            .and_then(|text| text.parse::<jiff::civil::Time>().ok())
            .ok_or_else(|| Error::refused("Enter a local time such as 09:30."))?;
        input["timezone"] = payload["timezone"].clone();
        input["at_minute"] = json!(i16::from(time.hour()) * 60 + i16::from(time.minute()));
        let repeat = payload["repeat"]
            .as_str()
            .ok_or_else(|| Error::refused("Choose how often to repeat the request."))?;
        if let Some((frequency, day)) = repeat.split_once('-') {
            input["frequency"] = json!(frequency);
            input[if frequency == "weekly" {
                "weekday"
            } else {
                "monthday"
            }] = json!(day
                .parse::<i16>()
                .map_err(|_| Error::refused("Choose how often to repeat the request."))?);
        } else {
            input["frequency"] = json!(repeat);
        }
        ("update_schedule", super::UPDATE)
    } else if payload["type"] == "pause_request" {
        input["paused"] = json!(parts
            .next()
            .and_then(|v| v.parse::<bool>().ok())
            .ok_or(Error::Invalid)?);
        ("pause_request", super::UPDATE)
    } else {
        deleted = Some(json!({"id":id,"version":version+1}));
        ("delete_request", super::DELETE)
    };
    connections_ops::save_request(db, scope, credential, event, key, input).await?;
    Ok(deleted)
}

pub(crate) async fn restore(
    db: &mut Db,
    scope: &Scope,
    credential: &str,
    input: Value,
) -> Result<()> {
    connections_ops::save_request(db, scope, credential, "undo_delete", super::RESTORE, input).await
}
