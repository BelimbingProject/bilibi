//! Plain words for the keys the automation page lists: module ids, event
//! subscription ids, principal names, capability keys and stored rules. The
//! keys stay the contract (agents, search); a reader sees these words.

/// Joins `words` into one sentence-case phrase: the first word capitalised,
/// "ai" written "AI".
fn phrase<'a>(words: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for word in words.filter(|word| !word.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        if word.eq_ignore_ascii_case("ai") {
            out.push_str("AI");
        } else if out.is_empty() {
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                out.extend(first.to_uppercase());
                out.push_str(chars.as_str());
            }
        } else {
            out.push_str(word);
        }
    }
    out
}

fn split(text: &str) -> impl Iterator<Item = &str> {
    text.split(['.', '-', '_', '/'])
}

/// `base/principal_directory` reads "Principal directory": the module's own
/// name without its layer.
pub(super) fn module(id: &str) -> String {
    phrase(split(id.rsplit('/').next().unwrap_or(id)))
}

/// `base/watchers.triggers` reads "Triggers": the subscription's own name
/// after its module prefix.
pub(super) fn subscription(id: &str) -> String {
    phrase(split(id.rsplit('.').next().unwrap_or(id)))
}

/// `activity-mail-monitor` reads "Activity mail monitor".
pub(super) fn principal(name: &str) -> String {
    phrase(split(name))
}

/// `core.activity.mail.settle` reads "Settle activity mail": the action
/// first, then what it acts on, without a layer word (`admin`, `base`,
/// `core`) in front.
pub(super) fn capability(key: &str) -> String {
    let mut parts: Vec<&str> = key.split('.').collect();
    let Some(action) = parts.pop() else {
        return phrase(split(key));
    };
    if parts.len() > 1 && ["admin", "base", "core"].contains(&parts[0]) {
        parts.remove(0);
    }
    let verb = match action {
        "fail" => "mark",
        "execute" => "run",
        other => other,
    };
    // A target word that repeats the verb adds nothing ("Run watchers", not
    // "Run watchers run").
    let target = parts
        .iter()
        .flat_map(|part| split(part))
        .filter(|word| *word != verb);
    let tail = (action == "fail").then_some("failed");
    phrase(split(verb).chain(target).chain(tail))
}

/// A stored rule as words.
pub(super) fn rule(rule: &str) -> &'static str {
    match rule {
        "allow" => "Granted",
        "deny" => "Denied",
        _ => "No saved rule",
    }
}

/// Effective access said once: where it comes from only when no saved rule
/// decides it.
pub(super) fn effective(granted: bool, standing: bool, rule: &str) -> &'static str {
    match (granted, rule) {
        (true, "clear") if standing => "Granted by default",
        (true, _) => "Granted",
        (false, "deny") => "Denied",
        (false, _) => "Not granted",
    }
}
