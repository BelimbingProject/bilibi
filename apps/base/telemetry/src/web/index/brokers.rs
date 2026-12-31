//! The Brokers tab of `/system/machines`: the list, the dialog and the
//! changes, each through its contract.
use super::{Index, BROKERS};
use crate::web::{flash_map, instant, render, PAGE_SIZES};
use crate::{Broker, BrokerStatus, PAGES};
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_database::{Db, Error, Result};
use bilibi_datetime::DisplayContext;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    params, ActionLink, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card,
    ConfirmPhrase, Field, FlexRow, FlexTable, Fold, Form, Html, IconButton, InputKind, Modal,
    Pagination, SecretInput, StatusKind, Toggle, SECRET_MASK,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};

/// The broker dialog: what was filled in and what was refused.
#[derive(Default)]
pub(super) struct Draft {
    /// The broker being changed, as it was read; none for a new one.
    broker: Option<Broker>,
    values: HashMap<String, String>,
    errors: BTreeMap<String, Vec<String>>,
}

/// Why a contract did not do what was asked.
enum Refused {
    Fields(BTreeMap<String, Vec<String>>),
    Phrase(String),
    Message(String),
}

fn outcome(
    result: std::result::Result<Value, ContractError>,
) -> Result<std::result::Result<(), Refused>> {
    Ok(match result {
        Ok(_) => Ok(()),
        // Base Step-up and a lost session: the host prompts and comes back.
        Err(ContractError::Backend(
            error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
        )) => return Err(error),
        Err(ContractError::InvalidInput(fields)) => Err(Refused::Fields(fields)),
        Err(ContractError::Backend(Error::Refused(message))) => Err(Refused::Phrase(message)),
        Err(error) => Err(Refused::Message(match error {
            ContractError::Forbidden | ContractError::Backend(Error::Forbidden) => {
                bilibi_ui::forbidden("change brokers")
            }
            ContractError::NotFound | ContractError::Backend(Error::NotFound) => {
                "This broker was already deleted.".into()
            }
            error if error.is_conflict() => bilibi_ui::stale_record().into(),
            _ => "The change was not saved. Try again.".into(),
        })),
    })
}

/// System Settings, narrowed to the two that decide where a connector may go.
const CONNECTOR_SETTINGS: &str = "/system/settings?keys=integration.connector_private_networks,integration.connector_allowed_destinations";

/// System Settings, on the one limit a broker has reached.
fn limit_setting(code: &str) -> Option<(&'static str, &'static str, &'static str)> {
    Some(match code {
        "machine_limit" => (
            "Too many machines. ",
            "Raise the machine limit",
            "/system/settings?keys=telemetry.broker_machines_max",
        ),
        "value_limit" => (
            "Too many values. ",
            "Raise the value limit",
            "/system/settings?keys=telemetry.broker_values_max",
        ),
        "history_limit" => (
            "History is full. ",
            "Raise the history limit",
            "/system/settings?keys=telemetry.history_readings_max",
        ),
        _ => return None,
    })
}

/// What went wrong with a broker and what to do about it.
fn advice(code: &str) -> &'static str {
    match code {
        "destination_refused" => "Ask your administrator to allow this address.",
        "unreachable" => "Nothing answered. Check the host and port.",
        "tls_failed" => "The secure connection failed. Check the port and the certificate.",
        "sign_in_refused" => "Check the user name and password.",
        "subscription_refused" => "Let this user read spBv1.0/# on the broker.",
        "connection_refused" => "The broker refused the connection.",
        "not_a_broker" => "This is not answering as an MQTT broker. Check the port and TLS.",
        "password_unreadable" => "Enter the password again.",
        "machine_limit" => "Too many machines. Ask your administrator to raise the limit.",
        "value_limit" => "Too many values. Ask your administrator to raise the limit.",
        "history_limit" => "History is full, so the oldest readings are deleted.",
        _ => "The connection dropped. Retrying.",
    }
}

fn broker_status(status: &BrokerStatus) -> Result<Html> {
    let (kind, text) = match status {
        BrokerStatus::Off => (BadgeKind::Neutral, "Off"),
        BrokerStatus::Connecting => (BadgeKind::Warning, "Connecting"),
        BrokerStatus::Connected => (BadgeKind::Success, "Connected"),
        BrokerStatus::Limited(_) => (BadgeKind::Warning, "Limit reached"),
        BrokerStatus::Failed(_) => (BadgeKind::Danger, "Not connected"),
    };
    render(Badge::status(kind, text))
}

/// What to do about a broker that did not connect or is at a limit. `allows`:
/// the reader may change the installation's settings.
fn problem(id: &str, status: &BrokerStatus, allows: bool) -> Result<Html> {
    let (code, link) = match status {
        BrokerStatus::Failed(code) => (
            code,
            (code == "destination_refused").then_some((
                "Address not allowed. ",
                "Allow in System Settings",
                CONNECTOR_SETTINGS,
            )),
        ),
        BrokerStatus::Limited(code) => (code, limit_setting(code)),
        _ => return Ok(Html::text("—")),
    };
    Ok(match link.filter(|_| allows) {
        Some((lead, title, href)) => {
            let mut out = Html::text(lead);
            out.push(&render(ActionLink {
                id: &format!("telemetry-broker-{id}-allow"),
                icon: "forward",
                title,
                href,
                body: Html::text(title),
                ..ActionLink::default()
            })?);
            out
        }
        None => Html::text(advice(code)),
    })
}

pub(super) fn broker_columns() -> Vec<BuiltinColumn> {
    vec![
        BuiltinColumn::new("name", "Name"),
        BuiltinColumn::new("address", "Address"),
        BuiltinColumn::new("status", "Status"),
        BuiltinColumn::new("problem", "Problem"),
        BuiltinColumn::new("last_message", "Last message"),
    ]
}

impl Index {
    async fn find(&self, db: &Db, scope: &Scope, id: &str) -> Result<Option<Broker>> {
        let id: i64 = id.parse().map_err(|_| Error::Invalid)?;
        let client = db.get().await?;
        match self.pages.telemetry.broker(&**client, scope, id).await {
            Ok(broker) => Ok(Some(broker)),
            Err(Error::NotFound) => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn submit(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
    ) -> Result<std::result::Result<(), Refused>> {
        let call = Call {
            scope,
            credential,
            service: PAGES,
            event,
            contract,
        };
        outcome(self.pages.contracts.submit(db, &call, input).await)
    }

    fn report(&mut self, result: std::result::Result<(), Refused>, done: String) {
        self.flash = Some(match result {
            Ok(()) => (StatusKind::Success, done),
            Err(Refused::Message(message) | Refused::Phrase(message)) => {
                (StatusKind::Error, message)
            }
            Err(Refused::Fields(fields)) => (
                StatusKind::Error,
                fields.into_values().flatten().collect::<Vec<_>>().join(" "),
            ),
        });
    }

    /// The dialog's form as the contract takes it, or the fields that cannot
    /// be read.
    fn input(draft: &Draft) -> std::result::Result<Value, BTreeMap<String, Vec<String>>> {
        let get = |key: &str| draft.values.get(key).map_or("", |value| value.trim());
        let tls = get("tls") == "true";
        let mut input = json!({
            "name": get("name"),
            "host": get("host"),
            "tls": tls,
            "username": get("username"),
            "host_id": get("host_id"),
        });
        let mut errors = BTreeMap::new();
        for (field, key) in [("port", "port"), ("history_days", "history_days")] {
            match get(key) {
                "" => {}
                text => match text.parse::<i64>() {
                    Ok(number) => input[field] = json!(number),
                    Err(_) => {
                        errors.insert(field.to_owned(), vec!["Use a whole number.".into()]);
                    }
                },
            }
        }
        // An emptied port goes back to the usual one, not to the saved one.
        if draft.broker.is_some() && get("port").is_empty() {
            input["port"] = json!(if tls { 8883 } else { 1883 });
        }
        // A saved password shows as a mask: left alone it is kept, cleared it
        // is removed, and typing into the mask replaces it.
        let saved = draft
            .broker
            .as_ref()
            .is_some_and(|broker| broker.has_password);
        match draft.values.get("password") {
            Some(typed) if saved && typed != SECRET_MASK => {
                input["password"] = json!(typed.replace('•', ""));
            }
            Some(typed) if !saved && !typed.is_empty() => input["password"] = json!(typed),
            _ => {}
        }
        if errors.is_empty() {
            Ok(input)
        } else {
            Err(errors)
        }
    }

    pub(super) async fn save(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        posted: HashMap<String, String>,
    ) -> Result<()> {
        let Some(mut draft) = self.draft.take() else {
            return Ok(());
        };
        draft.values = posted;
        draft.errors.clear();
        let mut input = match Self::input(&draft) {
            Ok(input) => input,
            Err(errors) => {
                draft.errors = errors;
                self.draft = Some(draft);
                return Ok(());
            }
        };
        let (event, contract, done) = match &draft.broker {
            Some(broker) => {
                input["id"] = json!(broker.id);
                input["version"] = json!(broker.version);
                ("update", "base.telemetry.broker.update", "Broker saved.")
            }
            None => ("create", "base.telemetry.broker.create", "Broker added."),
        };
        match self
            .submit(db, scope, credential, event, contract, input)
            .await?
        {
            Ok(()) => {
                if draft.broker.is_none() {
                    self.show("brokers");
                }
                self.flash = Some((StatusKind::Success, done.into()));
            }
            Err(Refused::Fields(errors)) => {
                draft.errors = errors;
                self.draft = Some(draft);
            }
            Err(Refused::Message(message) | Refused::Phrase(message)) => {
                self.flash = Some((StatusKind::Error, message));
                self.draft = Some(draft);
            }
        }
        Ok(())
    }

    /// The events of the Brokers tab and its dialogs.
    pub(super) async fn broker_event(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        match get("type").ok_or(Error::Invalid)? {
            "new" => {
                self.flash = None;
                self.draft = Some(Draft {
                    values: HashMap::from([
                        ("tls".into(), "true".into()),
                        (
                            "history_days".into(),
                            crate::brokers::HISTORY_DAYS.to_string(),
                        ),
                    ]),
                    ..Draft::default()
                });
            }
            "edit" => {
                self.flash = None;
                self.draft = self
                    .find(db, scope, get("key").unwrap_or_default())
                    .await?
                    .map(|broker| Draft {
                        values: HashMap::from([
                            ("name".into(), broker.name.clone()),
                            ("host".into(), broker.host.clone()),
                            ("port".into(), broker.port.to_string()),
                            ("tls".into(), broker.tls.to_string()),
                            ("username".into(), broker.username.clone()),
                            ("host_id".into(), broker.host_id.clone()),
                            ("history_days".into(), broker.history_days.to_string()),
                        ]),
                        errors: BTreeMap::new(),
                        broker: Some(broker),
                    });
            }
            "close" => self.draft = None,
            "create" | "update" => {
                let posted = params::form_values_checked(value, "broker", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.save(db, scope, credential, posted).await?;
            }
            "switch" => {
                if let Some(broker) = self.find(db, scope, get("key").unwrap_or_default()).await? {
                    let on = !broker.enabled;
                    let result = self
                        .submit(
                            db,
                            scope,
                            credential,
                            "switch",
                            "base.telemetry.broker.update",
                            json!({"id": broker.id, "version": broker.version, "enabled": on}),
                        )
                        .await?;
                    let done = if on {
                        "Listening to"
                    } else {
                        "Stopped listening to"
                    };
                    self.report(result, format!("{done} {}.", broker.name));
                }
            }
            "request_remove" => {
                self.flash = None;
                self.phrase_error.clear();
                self.delete = self.find(db, scope, get("key").unwrap_or_default()).await?;
            }
            "cancel_remove" => {
                self.delete = None;
                self.phrase_error.clear();
            }
            "remove" => {
                if let Some(broker) = self.delete.take() {
                    let call_scope = scope
                        .clone()
                        .presenting_deletion_phrase(ConfirmPhrase::posted(value));
                    let result = self
                        .submit(
                            db,
                            &call_scope,
                            credential,
                            "remove",
                            "base.telemetry.broker.delete",
                            json!({"id": broker.id, "version": broker.version}),
                        )
                        .await?;
                    match result {
                        Err(Refused::Phrase(message)) => {
                            self.phrase_error = message;
                            self.delete = Some(broker);
                        }
                        other => self.report(other, format!("{} was deleted.", broker.name)),
                    }
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    pub(super) async fn broker_table(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        brokers: &[Broker],
        display: &DisplayContext,
        manages: bool,
        allows: bool,
    ) -> Result<Html> {
        let page = self.state.paginate(brokers);
        let (shown, counts) = (page.entries, page.counts);
        self.rows = shown.len();
        let mut rows = Vec::with_capacity(shown.len());
        for broker in shown {
            let key = broker.id.to_string();
            let scheme = if broker.tls { "mqtts" } else { "mqtt" };
            let last = match broker.last_message_at {
                Some(at) => instant(display, at)?,
                None => Html::text("—"),
            };
            let mut row = FlexRow::new(key.clone())
                .slot("name", Html::text(&broker.name))
                .slot(
                    "address",
                    Html::text(&format!("{scheme}://{}:{}", broker.host, broker.port)),
                )
                .slot("status", broker_status(&broker.status)?)
                .slot("problem", problem(&key, &broker.status, allows)?)
                .slot("last_message", last);
            if manages {
                let listen = format!("Listen to {}", broker.name);
                let mut actions = render(Toggle {
                    on: broker.enabled,
                    label: &listen,
                    id: &format!("telemetry-broker-{key}-switch"),
                    event: "switch",
                    name: "key",
                    value: &key,
                    disabled: false,
                })?;
                let edit_aria = format!("Edit {}", broker.name);
                let delete_aria = format!("Delete {}", broker.name);
                for (base, event, suffix, aria_label) in [
                    (IconButton::edit("Edit"), "edit", "edit", edit_aria.as_str()),
                    (
                        IconButton::delete("Delete"),
                        "request_remove",
                        "delete",
                        delete_aria.as_str(),
                    ),
                ] {
                    actions.push(&render(IconButton {
                        id: &format!("telemetry-broker-{key}-{suffix}"),
                        event,
                        name: "key",
                        value: &key,
                        aria_label,
                        button_type: "button",
                        ..base
                    })?);
                }
                row.actions = actions;
            }
            rows.push(row);
        }
        BROKERS
            .load(
                db,
                scope,
                &mut self.brokers,
                shown.iter().map(|broker| broker.id),
            )
            .await?;
        // A healthy broker's card has no empty "Problem" line.
        let failed = brokers.iter().any(|broker| {
            matches!(
                broker.status,
                BrokerStatus::Failed(_) | BrokerStatus::Limited(_)
            )
        });
        let phone: &[&str] = if failed {
            &["name", "status", "problem", "address"]
        } else {
            &["name", "status", "address"]
        };
        let mut table = FlexTable::new("telemetry-brokers", self.brokers.flex_columns(), rows)
            .pagination(Pagination::new(
                "telemetry-brokers-pagination",
                counts,
                &PAGE_SIZES,
            ))
            .phone_columns(phone);
        self.brokers.apply_to(&mut table);
        table.caption = "Brokers";
        table.framed = false;
        table.actions = manages;
        render(Card {
            id: "telemetry-brokers-card",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })
    }

    pub(super) fn dialog(&self, draft: &Draft) -> Result<Html> {
        let value = |key: &str| draft.values.get(key).cloned().unwrap_or_default();
        let errors = |key: &str| draft.errors.get(key).cloned().unwrap_or_default();
        let field = |name: &str, label: &str| {
            Field::in_form("broker", name)
                .id(format!("telemetry-broker-{name}"))
                .label(label)
                .value(value(name))
                .errors(errors(name))
        };
        let mut body = Html::EMPTY;
        body.push(&render(
            field("name", "Name").attr("maxlength", "80").required(),
        )?);
        body.push(&render(
            field("host", "Host")
                .hint("A name such as broker.example.com, or an IP address.")
                .attr("maxlength", "300")
                .required(),
        )?);
        body.push(&render(
            field("port", "Port")
                .kind(InputKind::Number)
                .hint("Blank means 8883 with TLS, or 1883 without.")
                .attr("min", "1")
                .attr("max", "65535"),
        )?);
        body.push(&render(
            field("tls", "TLS")
                .kind(InputKind::Switch)
                .hint("Off sends the password and readings unencrypted."),
        )?);
        body.push(&render(
            field("username", "User name")
                .attr("maxlength", "255")
                .attr("autocomplete", "off"),
        )?);
        let mut secret_box =
            SecretInput::new("telemetry-broker-password", "broker[password]", "password")
                .label("Password");
        if draft
            .broker
            .as_ref()
            .is_some_and(|broker| broker.has_password)
        {
            secret_box = secret_box.stored();
        }
        secret_box.errors = errors("password");
        body.push(&render(secret_box)?);
        body.push(&render(
            field("history_days", "Keep history (days)")
                .kind(InputKind::Number)
                .attr("min", "1")
                .attr("max", "3650"),
        )?);
        let host_id = value("host_id");
        body.push(&render(Fold {
            id: "telemetry-broker-advanced",
            title: "Sparkplug host ID",
            summary: if host_id.is_empty() {
                "Automatic"
            } else {
                &host_id
            },
            open: !errors("host_id").is_empty(),
            body: render(
                field("host_id", "Host ID")
                    .hint("Set it only if your machines wait for a named host.")
                    .attr("maxlength", "64"),
            )?,
        })?);
        let editing = draft.broker.is_some();
        let mut actions = render(Button {
            event: "close",
            button_type: "button",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            variant: ButtonVariant::Primary,
            button_type: "submit",
            working: if editing { "Saving…" } else { "Adding…" },
            body: Html::text(if editing { "Save" } else { "Add broker" }),
            ..Button::default()
        })?);
        render(Modal {
            id: "telemetry-broker-dialog",
            title: if editing { "Edit broker" } else { "New broker" },
            cancel_event: "close",
            close_icon: true,
            flash: Some(flash_map(&self.flash)),
            body: render(Form {
                id: "telemetry-broker-form",
                event: if editing { "update" } else { "create" },
                body,
                actions,
                ..Form::default()
            })?,
            ..Modal::default()
        })
    }
}
