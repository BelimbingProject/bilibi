//! Structured identity-provider group -> role mapping rows for `/companies/{id}/sso`.
use crate::Error;
use askama::Template;
use bilibi_ui::{
    Alert, Button, Choice, Field, Html, IconButton, InputKind, MultiSelect, StatusKind,
};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default)]
pub(super) struct RoleMappingRow {
    pub group: String,
    pub roles: Vec<i64>,
}

#[derive(Template)]
#[template(
    source = r#"{% import "forms.html" as forms %}{% call forms::section(labelledby="sso-role-mappings-heading", heading="Group role mappings") %}{% call forms::fields(fields=parts) %}{% endcall %}{% endcall %}"#,
    ext = "html"
)]
struct MappingSection {
    parts: Vec<Html>,
}

#[derive(Template)]
#[template(
    source = r#"{% import "forms.html" as forms %}{% call forms::field_row(fields=pair, columns=3) %}{% call forms::control_group(controls=controls) %}{% endcall %}{% endcall %}"#,
    ext = "html"
)]
struct MappingRowView {
    pair: Vec<Html>,
    controls: Vec<Html>,
}

pub(super) fn method_field(method: &str) -> std::result::Result<Html, Error> {
    let mut methods = vec![Choice::new("OpenID Connect (OIDC)", "oidc")];
    if !method.is_empty() && method != "oidc" {
        methods.push(Choice::new(method, method));
    }
    Html::render(
        &Field::named("method")
            .kind(InputKind::Select)
            .label("Sign-in method")
            .options(methods)
            .value(method),
    )
    .map_err(|_| Error::Internal)
}

pub(super) fn from_map(map: &BTreeMap<String, Vec<i64>>) -> Vec<RoleMappingRow> {
    map.iter()
        .map(|(group, roles)| RoleMappingRow {
            group: group.clone(),
            roles: roles.clone(),
        })
        .collect()
}

fn single_line(group: &str) -> bool {
    !group.contains(['\r', '\n', '\0'])
}

pub(super) fn read_rows(value: &Value, current: &[RoleMappingRow]) -> Vec<RoleMappingRow> {
    let count = value
        .get("role_map_count")
        .and_then(Value::as_str)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(current.len())
        .min(200);
    let mut rows = Vec::with_capacity(count);
    for i in 0..count {
        let group_key = format!("role_map_group_{i}");
        let roles_key = format!("role_map_roles_{i}[]");
        let group = current
            .get(i)
            .filter(|row| !single_line(&row.group))
            .map(|row| row.group.as_str())
            .or_else(|| value.get(&group_key).and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();
        let roles = match value.get(&roles_key) {
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .filter_map(|v| v.parse::<i64>().ok())
                .filter(|id| *id > 0)
                .collect(),
            Some(Value::String(one)) => one
                .parse::<i64>()
                .ok()
                .filter(|id| *id > 0)
                .into_iter()
                .collect(),
            _ => Vec::new(),
        };
        rows.push(RoleMappingRow { group, roles });
    }
    rows
}

pub(super) fn to_map(
    rows: &[RoleMappingRow],
) -> std::result::Result<BTreeMap<String, Vec<i64>>, String> {
    let mut map = BTreeMap::new();
    for (idx, row) in rows.iter().enumerate() {
        let group = &row.group;
        if group.is_empty() && row.roles.is_empty() {
            continue;
        }
        if group.is_empty() {
            return Err(format!("Group mapping {}: enter a group name.", idx + 1));
        }
        if map.insert(group.clone(), row.roles.clone()).is_some() {
            return Err(format!("Group “{group}” already has a mapping. Keep one row for it."));
        }
    }
    Ok(map)
}

pub(super) fn render_editor(
    rows: &[RoleMappingRow],
    roles: &[Choice],
    error: Option<&String>,
) -> std::result::Result<Html, Error> {
    let mut parts = vec![Html::render(
        &Field::named("role_map_count")
            .id("sso-role-map-count")
            .kind(InputKind::Hidden)
            .value(rows.len().to_string()),
    )
    .map_err(|_| Error::Internal)?];

    if let Some(msg) = error {
        parts.push(
            Html::render(&Alert {
                kind: StatusKind::Error,
                id: "role_mapping",
                body: Html::text(msg),
                ..Alert::default()
            })
            .map_err(|_| Error::Internal)?,
        );
    }

    for (i, row) in rows.iter().enumerate() {
        let mut group_field = Field::named(format!("role_map_group_{i}"))
            .id(format!("sso-role-map-group-{i}"))
            .label("Provider group")
            .value(&row.group);
        if !single_line(&row.group) {
            group_field = group_field.readonly();
        }
        let group_field = Html::render(&group_field).map_err(|_| Error::Internal)?;
        let roles_field = Html::render(
            &MultiSelect::new(
                format!("sso-role-map-roles-{i}"),
                format!("role_map_roles_{i}[]"),
            )
            .label("Roles")
            .options(roles.to_vec())
            .values(row.roles.iter().map(i64::to_string).collect())
            .wrap_chips(),
        )
        .map_err(|_| Error::Internal)?;
        let index_str = i.to_string();
        let remove = Html::render(&IconButton {
            id: &format!("sso-role-map-remove-{i}"),
            event: "remove_role_mapping",
            name: "index",
            value: &index_str,
            ..IconButton::delete(&format!("Remove group mapping {}", i + 1))
        })
        .map_err(|_| Error::Internal)?;
        parts.push(
            Html::render(&MappingRowView {
                pair: vec![group_field, roles_field],
                controls: vec![remove],
            })
            .map_err(|_| Error::Internal)?,
        );
    }
    parts.push(
        Html::render(&Button {
            id: "sso-role-map-add",
            button_type: "button",
            event: "add_role_mapping",
            body: Html::text("Add group mapping"),
            ..Button::default()
        })
        .map_err(|_| Error::Internal)?,
    );
    Html::render(&MappingSection { parts }).map_err(|_| Error::Internal)
}
