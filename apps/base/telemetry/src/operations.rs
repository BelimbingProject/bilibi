//! The operations agents and the page call (`base.telemetry.*`): thin adapters
//! over the `Telemetry` facade with the sealed scope the registry proved.
use crate::{
    BrokerDraft, BrokerStatus, Checked, FieldError, Machine, MachineList, Telemetry, MANAGE, VIEW,
};
use bilibi_agent_api::{
    text_field, Channels, Definitions, Guide, Handler, Operation, OperationClient, OperationFuture,
    ReadHandler, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
    time::SystemTime,
};

static BOUND: OnceLock<Arc<Telemetry>> = OnceLock::new();
pub(crate) fn bind(telemetry: Arc<Telemetry>) -> bilibi_module_registry::Result<()> {
    BOUND.set(telemetry).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate telemetry binding".into())
    })
}
fn bound() -> bilibi_agent_api::Result<&'static Arc<Telemetry>> {
    BOUND.get().ok_or(Error::Internal.into())
}

fn found(error: Error) -> bilibi_agent_api::Error {
    match error {
        Error::NotFound => bilibi_agent_api::Error::NotFound,
        other => other.into(),
    }
}
fn checked<T>(checked: Checked<T>) -> bilibi_agent_api::Result<T> {
    checked.map_err(|errors: Vec<FieldError>| {
        let mut fields: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for error in errors {
            fields
                .entry(error.field.to_owned())
                .or_default()
                .push(error.message);
        }
        bilibi_agent_api::Error::InvalidInput(fields)
    })
}
fn number(input: &Value, field: &str) -> bilibi_agent_api::Result<i64> {
    input[field].as_i64().ok_or(Error::Invalid.into())
}
fn time(at: SystemTime) -> Value {
    jiff::Timestamp::try_from(at).map_or(Value::Null, |at| json!(at.to_string()))
}
fn instant(input: &Value, field: &str) -> bilibi_agent_api::Result<Option<SystemTime>> {
    input[field]
        .as_str()
        .map(|text| {
            text.parse::<jiff::Timestamp>()
                .map(SystemTime::from)
                .map_err(|_| {
                    bilibi_agent_api::invalid(field, "Use a time such as 2026-12-29T08:00:00Z.")
                })
        })
        .transpose()
}

/// Lays the given fields over `draft`.
fn apply(mut draft: BrokerDraft, input: &Value) -> BrokerDraft {
    for (field, value) in [
        ("name", &mut draft.name),
        ("host", &mut draft.host),
        ("username", &mut draft.username),
    ] {
        if input[field].is_string() {
            *value = text_field(input, field);
        }
    }
    if let Some(tls) = input["tls"].as_bool() {
        draft.tls = tls;
    }
    if let Some(enabled) = input["enabled"].as_bool() {
        draft.enabled = enabled;
    }
    if let Some(value) = input.get("port") {
        draft.port = value.as_i64();
    }
    if let Some(value) = input["history_days"].as_i64() {
        draft.history_days = Some(value);
    }
    if let Some(value) = input["host_id"].as_str() {
        draft.host_id = Some(value.to_owned());
    }
    draft.password = input["password"].as_str().map(str::to_owned);
    draft
}
fn new_draft(input: &Value) -> BrokerDraft {
    apply(
        BrokerDraft {
            tls: true,
            enabled: true,
            ..BrokerDraft::default()
        },
        input,
    )
}

fn machine_json(machine: &Machine) -> Value {
    json!({
        "id": machine.id, "name": machine.name(), "group_id": machine.group,
        "edge_node_id": machine.node, "device_id": machine.device,
        "status": machine.status.code(), "broker_id": machine.broker_id,
        "broker": machine.broker, "metric_count": machine.metrics,
        "last_seen_at": time(machine.last_seen_at),
    })
}

enum Read {
    Brokers,
    Machines,
    Machine,
    Readings,
}
impl ReadHandler for Read {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn call<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let telemetry = bound()?;
            let client = client.sql_client().await?;
            let value = match self {
                Self::Brokers => Value::Array(
                    telemetry
                        .brokers(client, scope)
                        .await
                        .map_err(found)?
                        .iter()
                        .map(|broker| {
                            let mut facts = broker.facts();
                            let (status, error) = match &broker.status {
                                BrokerStatus::Off => ("off", Value::Null),
                                BrokerStatus::Connecting => ("connecting", Value::Null),
                                BrokerStatus::Connected => ("connected", Value::Null),
                                BrokerStatus::Limited(code) => ("connected", json!(code)),
                                BrokerStatus::Failed(code) => ("failed", json!(code)),
                            };
                            facts["status"] = json!(status);
                            facts["error"] = error;
                            facts["last_message_at"] =
                                broker.last_message_at.map_or(Value::Null, time);
                            facts
                        })
                        .collect(),
                ),
                Self::Machines => {
                    let page = input["page"].as_i64().unwrap_or(1).clamp(1, 1_000_000);
                    let search = text_field(input, "search");
                    let (machines, total) = telemetry
                        .machines(
                            client,
                            scope,
                            MachineList {
                                search: &search,
                                sort: "machine",
                                descending: false,
                                limit: 100,
                                offset: (page - 1) * 100,
                            },
                        )
                        .await
                        .map_err(found)?;
                    json!({"total": total, "page": page, "entries": machines.iter().map(machine_json).collect::<Vec<_>>()})
                }
                Self::Machine => {
                    let id = number(input, "id")?;
                    let machine = telemetry.machine(client, scope, id).await.map_err(found)?;
                    let mut value = machine_json(&machine);
                    value["metrics"] = telemetry
                        .metrics(client, scope, id)
                        .await
                        .map_err(found)?
                        .into_iter()
                        .map(|metric| {
                            json!({
                                "id": metric.id, "name": metric.name, "unit": metric.unit,
                                "value": metric.value, "at": metric.at.map_or(Value::Null, time),
                            })
                        })
                        .collect();
                    value
                }
                Self::Readings => Value::Array(
                    telemetry
                        .readings(
                            client,
                            scope,
                            number(input, "metric_id")?,
                            instant(input, "since")?,
                            instant(input, "until")?,
                            input["limit"].as_i64().unwrap_or(100),
                        )
                        .await
                        .map_err(found)?
                        .into_iter()
                        .map(|reading| json!({"at": time(reading.at), "value": reading.value}))
                        .collect(),
                ),
            };
            Ok(value.into())
        })
    }
}

enum Write {
    Create,
    Update,
    Delete,
}
impl WriteHandler for Write {
    fn owner(&self) -> &'static str {
        MODULE
    }
    fn creates_import_target(&self) -> bool {
        false
    }
    fn creates(&self) -> Option<bilibi_agent_api::CreatedRecord> {
        matches!(self, Self::Create).then_some(bilibi_agent_api::CreatedRecord {
            kind: "telemetry_broker",
            id_pointer: "/id",
        })
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(crate::web::INDEX))
    }
    fn check_review_draft<'a>(
        &'a self,
        _client: &'a dyn OperationClient,
        scope: &'a Scope,
        _input: &'a Value,
        _review_schema: &'a mut Value,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = bilibi_agent_api::Result<()>> + Send + 'a>,
    > {
        Box::pin(async move {
            if matches!(self, Self::Delete) && !scope.person_acting() {
                return Err(Error::from(bilibi_tenancy::DeletionRefusal::NotAPerson).into());
            }
            Ok(())
        })
    }
    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let telemetry = bound()?;
            let client = client.sql_client().await?;
            let value = match self {
                Self::Create => {
                    let draft = new_draft(input);
                    let (_, after) = checked(
                        telemetry
                            .preview(client, scope, None, &draft)
                            .await
                            .map_err(found)?,
                    )?;
                    json!({"summary": format!("Add the broker “{}”", draft.name.trim()), "after": after})
                }
                Self::Update => {
                    let id = number(input, "id")?;
                    let current = telemetry.broker(client, scope, id).await.map_err(found)?;
                    let draft = apply(Telemetry::draft(&current), input);
                    let (before, after) = checked(
                        telemetry
                            .preview(client, scope, Some((id, number(input, "version")?)), &draft)
                            .await
                            .map_err(found)?,
                    )?;
                    json!({
                        "summary": format!("Change the broker “{}”", current.name),
                        "before": before.map(|broker| broker.facts()), "after": after,
                    })
                }
                Self::Delete => {
                    bilibi_authz::authorize_key(client, scope, MANAGE).await?;
                    let current = telemetry
                        .broker(client, scope, number(input, "id")?)
                        .await
                        .map_err(found)?;
                    if current.version != number(input, "version")? {
                        return Err(Error::Conflict.into());
                    }
                    if !scope.person_acting() {
                        return Err(Error::from(bilibi_tenancy::DeletionRefusal::NotAPerson).into());
                    }
                    json!({
                        "summary": format!("Delete the broker “{}”", current.name),
                        "consequence": "Machines and history from this broker are deleted for good.",
                        "before": current.facts(),
                    })
                }
            };
            Ok(value.into())
        })
    }
    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let telemetry = bound()?;
            let value = match self {
                Self::Create => checked(
                    telemetry
                        .create(tx, scope, &new_draft(input))
                        .await
                        .map_err(found)?,
                )?
                .facts(),
                Self::Update => {
                    let id = number(input, "id")?;
                    let current = telemetry.broker(tx.sql(), scope, id).await.map_err(found)?;
                    let draft = apply(Telemetry::draft(&current), input);
                    checked(
                        telemetry
                            .update(tx, scope, id, number(input, "version")?, &draft)
                            .await
                            .map_err(found)?,
                    )?
                    .facts()
                }
                Self::Delete => {
                    let id = number(input, "id")?;
                    telemetry
                        .remove(tx, scope, id, number(input, "version")?)
                        .await
                        .map_err(found)?;
                    json!({"id": id, "deleted": true})
                }
            };
            Ok(value.into())
        })
    }
}

fn id_schema() -> Value {
    json!({"type":"integer","minimum":1})
}
fn version_schema() -> Value {
    json!({"type":"integer","minimum":1,"description":"The version you read; a changed broker is refused."})
}
fn broker_fields() -> Value {
    json!({
        "name":{"type":"string","maxLength":80,"description":"A name for the broker, such as the plant."},
        "host":{"type":"string","maxLength":300,"description":"Host name or IP address. mqtts://host:8883 is read into host, TLS and port."},
        "port":{"type":"integer","minimum":1,"maximum":65535,"description":"Left out: 8883 with TLS, 1883 without."},
        "tls":{"type":"boolean","description":"Encrypt the connection. Default true."},
        "username":{"type":"string","maxLength":255},
        "password":{"type":"string","maxLength":1024,"writeOnly":true,"description":"Kept encrypted and never shown. Left out keeps the saved one, except when host, port or tls changes. Empty removes it."},
        "host_id":{"type":"string","maxLength":64,"description":"The Sparkplug host ID. Edge nodes that wait for a primary host must use it. Left out: one is made."},
        "history_days":{"type":"integer","minimum":1,"maximum":3650,"description":"Days of history to keep. Default 30."},
        "enabled":{"type":"boolean","description":"Whether to listen. Default true."},
    })
}
fn create_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["name","host"],"properties":broker_fields()})
}
fn update_schema() -> Value {
    let mut properties = broker_fields();
    properties["id"] = id_schema();
    properties["version"] = version_schema();
    json!({"type":"object","additionalProperties":false,"required":["id","version"],"properties":properties})
}
fn delete_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["id","version"],"properties":{"id":id_schema(),"version":version_schema()}})
}
fn no_input() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{}})
}
fn machines_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"properties":{
        "search":{"type":"string","maxLength":255,"description":"Part of a group, edge node, device or broker name."},
        "page":{"type":"integer","minimum":1,"description":"100 machines a page."}
    }})
}
fn machine_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["id"],"properties":{"id":id_schema()}})
}
fn readings_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["metric_id"],"properties":{
        "metric_id":{"type":"integer","minimum":1,"description":"A metric id from base.telemetry.machine.get."},
        "since":{"type":"string","description":"UTC time, such as 2026-12-29T08:00:00Z."},
        "until":{"type":"string","description":"UTC time, not included."},
        "limit":{"type":"integer","minimum":1,"maximum":1000,"description":"Newest first. Default 100."}
    }})
}
fn broker_output() -> Value {
    json!({"type":"object","description":"The broker: id, name, host, port, tls, username, password_saved, host_id, history_days, enabled and version."})
}
fn brokers_output() -> Value {
    json!({"type":"array","description":"The brokers with their status (off, connecting, connected or failed), error code and last message time. A connected broker has an error code when it is at a limit."})
}
fn machines_output() -> Value {
    json!({"type":"object","description":"total, page and entries: id, name, group_id, edge_node_id, device_id, status (online, offline or no_connection), broker, metric_count and last_seen_at."})
}
fn machine_output() -> Value {
    json!({"type":"object","description":"The machine with its metrics: id, name, unit, latest value and its time."})
}
fn readings_output() -> Value {
    json!({"type":"array","description":"at and value, newest first."})
}
fn delete_output() -> Value {
    json!({"type":"object","properties":{"id":{"type":"integer"},"deleted":{"type":"boolean"}}})
}

const MODULE: &str = "base/telemetry";
inventory::submit! { Contribution::new(DEFINITIONS, "base/telemetry.agent", Provenance { module: MODULE, source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: "base.telemetry.broker.list", title: "List MQTT brokers", summary: "The brokers Bilibi listens to for machine telemetry, with their connection status.", keywords: &["mqtt", "broker", "sparkplug", "telemetry", "iot"], capability: VIEW, input: no_input, output: brokers_output, handler: Handler::Read(&Read::Brokers), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.telemetry.broker.create", title: "Add an MQTT broker", summary: "Connect an MQTT broker and start receiving Sparkplug B machine telemetry.", keywords: &["mqtt", "broker", "sparkplug", "machine", "connector", "opc ua"], capability: MANAGE, input: create_schema, output: broker_output, handler: Handler::SafeWrite(&Write::Create), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.telemetry.broker.update", title: "Change an MQTT broker", summary: "Change a broker's settings or switch listening on or off.", keywords: &["mqtt", "broker", "password", "enable", "disable"], capability: MANAGE, input: update_schema, output: broker_output, handler: Handler::SafeWrite(&Write::Update), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.telemetry.broker.delete", title: "Delete an MQTT broker", summary: "Delete a broker with its machines and their history.", keywords: &["mqtt", "broker", "remove"], capability: MANAGE, input: delete_schema, output: delete_output, handler: Handler::SafeWrite(&Write::Delete), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.telemetry.machine.list", title: "List machines", summary: "Edge nodes and devices that report telemetry, with their status.", keywords: &["machine", "equipment", "sensor", "online", "telemetry"], capability: VIEW, input: machines_schema, output: machines_output, handler: Handler::Read(&Read::Machines), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.telemetry.machine.get", title: "Read a machine", summary: "One machine with every metric and its latest value.", keywords: &["machine", "metric", "value", "temperature", "telemetry"], capability: VIEW, input: machine_schema, output: machine_output, handler: Handler::Read(&Read::Machine), channels: Channels::Every, step_up: &[] },
        Operation { key: "base.telemetry.reading.list", title: "Read a metric's history", summary: "The values one machine metric had over time.", keywords: &["history", "trend", "readings", "telemetry"], capability: VIEW, input: readings_schema, output: readings_output, handler: Handler::Read(&Read::Readings), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[Guide { key: "base.telemetry", title: "Machine telemetry", summary: "How machines report to Bilibi over MQTT Sparkplug B, and how OPC UA equipment joins through a gateway.", keywords: &["mqtt", "sparkplug", "opc ua", "gateway", "iot", "plc", "scada"], capability: VIEW,
        body: "Bilibi receives machine telemetry as a Sparkplug B (MQTT) host. The machines or their gateway publish to an MQTT broker the organisation runs; add that broker with base.telemetry.broker.create and Bilibi subscribes to spBv1.0/#. Machines appear when they send their birth certificates, which Bilibi asks for after connecting.\n\nEquipment that speaks OPC UA connects through an OPC UA to Sparkplug B gateway that publishes to the same broker. Bilibi does not speak OPC UA itself.\n\nA broker on a private network is refused until the server administrator allows it in System Settings under Connectors. The status failed carries a code: destination_refused (the server may not reach that address), unreachable, tls_failed, sign_in_refused, subscription_refused, connection_refused, not_a_broker, connection_lost, password_unreadable or storage_unavailable. A connected broker at a limit carries machine_limit or value_limit (new machines or values are left out) or history_limit (the oldest readings are deleted); the server administrator raises the limits in System Settings under Machines.\n\nBilibi never writes to a machine. The only command it sends is Node Control/Rebirth, which asks an edge node to send its names and values again." }],
}) }
