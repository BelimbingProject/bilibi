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
    if apps.len() > 1 {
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
    } else {
        body.push(&render(
            &Field::named("connection")
                .kind(InputKind::Hidden)
                .id(format!("app-{index}"))
                .value(default.id.to_string()),
        )?);
    }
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
    state: &ListState,
    deleted: bool,
) -> Result<Html> {
    let client = db.get().await?;
    let records = super::list(&**client, scope).await.map_err(|e| match e {
        bilibi_agent_api::Error::Backend(err) => err,
        _ => Error::Forbidden,
    })?;
    let notice = if deleted {
        render(&Deleted {
            undo: render(&Button {
                event: "undo_delete",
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
    for r in records {
        let text = |key: &str| r[key].as_str().unwrap_or_default();
        let paused = r["paused"] == true;
        let token = format!("{}:{}:{}", r["id"], r["version"], !paused);
        let mut row = FlexRow::new(r["id"].to_string())
            .slot("request", Html::text(text("text")))
            .slot("app", Html::text(text("app")))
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
            let at = text("next_run_at")
                .parse::<jiff::Timestamp>()
                .map_err(|_| Error::Internal)?;
            row = row.slot(
                "next",
                Html::text(&display.render(at, Format::DateTime, Precision::Minute).text),
            );
        }
        let result = match text("last_result") {
            "access_lost" => "Check access in AI Connect.",
            "connection_off" => "Turn on the app in AI Connect.",
            "conversation_limit" => "Ask for a higher chat limit.",
            "away" => "Switch the app back to this tenant.",
            "expired" => "Chat history expired",
            "queue_full" => "Open the app to collect messages.",
            _ => match text("message_status") {
                "queued" => "Waiting for the app",
                "delivered" | "read" => "Collected",
                "replied" => "Read reply",
                "not_delivered" => "Not delivered",
                _ => "—",
            },
        };
        let status = if let Some(id) = r["conversation_id"].as_str() {
            render(&Button {
                href: &format!("/ai/chat/{id}"),
                body: Html::text(result),
                ..Button::default()
            })?
        } else {
            Html::text(result)
        };
        row = row.slot("result", status);
        row.actions = render(&IconButton {
            event: "delete_request",
            name: "request",
            value: &token,
            ..IconButton::new("trash", "Delete saved request")
        })?;
        rows.push(row);
    }
    let columns = [
        ("request", "Request"),
        ("app", "AI app"),
        ("next", "Next run"),
        ("result", "Last run"),
        ("enabled", "Active"),
    ]
    .map(|(key, title)| FlexColumn::new(key, key, title).unsortable().fixed())
    .to_vec();
    let mut table = FlexTable::new("saved-requests", columns, rows);
    table.actions = true;
    table.sort_by = state.sort_by.as_deref();
    table.sort_dir = state.sort_dir;
    table.phone_columns = vec!["request", "app", "next", "result", "enabled"];
    let mut body = notice;
    body.push(&render(&table)?);
    Ok(body)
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
    let (event, key) = if payload["type"] == "pause_request" {
        input["paused"] = json!(parts
            .next()
            .and_then(|v| v.parse::<bool>().ok())
            .ok_or(Error::Invalid)?);
        ("pause_request", super::UPDATE)
    } else {
        let client = db.get().await?;
        let record = super::list(&**client, scope)
            .await
            .map_err(|e| match e {
                bilibi_agent_api::Error::Backend(err) => err,
                _ => Error::Forbidden,
            })?
            .into_iter()
            .find(|r| r["id"] == id)
            .ok_or(Error::NotFound)?;
        let mut restore = serde_json::Map::new();
        for field in [
            "connection_id",
            "company_id",
            "text",
            "frequency",
            "at_minute",
            "weekday",
            "monthday",
            "timezone",
            "paused",
        ] {
            if !record[field].is_null() {
                restore.insert(field.into(), record[field].clone());
            }
        }
        deleted = Some(Value::Object(restore));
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
    connections_ops::save_request(db, scope, credential, "undo_delete", super::CREATE, input).await
}
