//! Canonical digest of a plan's stable review fields, shared across agent doors
//! so transport delivery notes (such as waiting chat counts) cannot invalidate
//! a reviewed plan while any change to target, inputs, defaults, warnings or
//! permission still does.
use bilibi_tenancy::Scope;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut fields: Vec<(&String, &Value)> = map.iter().collect();
            fields.sort_by(|a, b| a.0.cmp(b.0));
            Value::Object(
                fields
                    .into_iter()
                    .map(|(name, value)| (name.clone(), canonical(value)))
                    .collect(),
            )
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

pub(crate) fn attach_digest(scope: &Scope, origin: &str, response: &mut Value) {
    let bound = json!({
        "version": 1,
        "origin": origin.trim_end_matches('/'),
        "tenant_id": scope.tenant(),
        "work_company_id": response.get("work_company_id").unwrap_or(&Value::Null),
        "company_left_out": scope
            .withheld_company()
            .map(crate::mcp::company_left_out)
            .unwrap_or(Value::Null),
        "instance": response.get("instance").unwrap_or(&Value::Null),
        "valid": response.get("valid").unwrap_or(&Value::Null),
        "operations": response.get("operations").unwrap_or(&Value::Null),
        "results": response.get("results").unwrap_or(&Value::Null),
        "permission": response.get("permission").unwrap_or(&Value::Null),
        "permission_label": response.get("permission_label").unwrap_or(&Value::Null),
        "permission_cap": response.get("permission_cap").unwrap_or(&Value::Null),
        "permission_cap_label": response.get("permission_cap_label").unwrap_or(&Value::Null),
        "without_approval": response.get("without_approval").unwrap_or(&Value::Null),
    });
    let digest: String = Sha256::digest(canonical(&bound).to_string().as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    response["review_digest"] = json!(digest);
}
