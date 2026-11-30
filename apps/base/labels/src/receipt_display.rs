//! The reviewed preview of an undo, as one plain line. A preview that carries
//! an `audience_preview` (a whole menu or list as the reader sees it, drawn
//! for a review card) gives its summary alone.
use serde_json::Value;

pub(crate) fn preview_text(value: &Value) -> String {
    fn walk(value: &Value, prefix: &str, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, item) in map {
                    if key == "summary" {
                        continue;
                    }
                    let name = if key == "plan" {
                        prefix.to_owned()
                    } else if prefix.is_empty() {
                        key.replace('_', " ")
                    } else {
                        format!("{prefix} › {}", key.replace('_', " "))
                    };
                    walk(item, &name, out);
                }
            }
            Value::Array(items) => {
                for (i, item) in items.iter().enumerate() {
                    walk(item, &format!("{prefix} {}", i + 1), out);
                }
            }
            _ => {
                let text = match value {
                    Value::Null => "None".to_owned(),
                    Value::String(text) => text.clone(),
                    _ => value.to_string(),
                };
                out.push(format!("{prefix}: {text}"));
            }
        }
    }
    let mut lines = Vec::new();
    if let Some(summary) = value["summary"].as_str() {
        lines.push(summary.to_owned());
    }
    if value.get("audience_preview").is_none() {
        walk(value, "", &mut lines);
    }
    lines.join(" · ")
}
