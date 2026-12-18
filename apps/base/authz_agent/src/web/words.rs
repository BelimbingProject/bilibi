//! Plain words for the keys the automation page lists: module ids, event
//! subscription ids, principal names, capability keys, schedule work labels and
//! stored rules. The keys stay the contract (agents, search); a reader sees
//! these words.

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

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// `base/principal_directory` reads "Principal directory": the module's own
/// name without its layer.
pub(super) fn module(id: &str) -> String {
    phrase(split(id.rsplit('/').next().unwrap_or(id)))
}

/// Strips raw internal layer and module prefixes from a scheduled task label
/// (`"Base Media draft cleanup"` -> `"Draft cleanup"`,
/// `"Core Agent chat message retention"` -> `"Chat message retention"`). When
/// only a single generic word would remain (`"Base Session expiry"`), keeps the
/// module name without the layer (`"Session expiry"`).
pub(super) fn work(task: &str, owner: &str) -> String {
    let layer = match owner.split('/').next().unwrap_or_default() {
        "base" => Some("Base"),
        "core" => Some("Core"),
        "domain" => Some("Domain"),
        "extension" => Some("Extension"),
        _ => None,
    };
    let rest = if let Some(layer) = layer {
        let owner_prefix = format!("{layer} {} ", module(owner));
        if let Some(after_module) = strip_prefix_ci(task, &owner_prefix) {
            let trimmed = after_module.trim();
            if trimmed.split_whitespace().count() >= 2 {
                trimmed
            } else {
                strip_prefix_ci(task, &format!("{layer} "))
                    .map(str::trim)
                    .unwrap_or(task)
            }
        } else {
            strip_prefix_ci(task, &format!("{layer} "))
                .map(str::trim)
                .unwrap_or(task)
        }
    } else {
        ["Base ", "Core ", "Domain ", "Extension "]
            .into_iter()
            .find_map(|prefix| strip_prefix_ci(task, prefix))
            .map(str::trim)
            .unwrap_or(task)
    };
    if rest == task {
        return task.to_owned();
    }
    phrase(rest.split_whitespace())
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

fn shares_stem(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    let common = a
        .bytes()
        .zip(b.bytes())
        .take_while(|(x, y)| x.eq_ignore_ascii_case(y))
        .count();
    common >= 5 && common.min(a.len()).min(b.len()) >= 5
}

/// Plain description of what `key` allows: prefers the capability's declared
/// description and falls back to a readable phrase built from `key` for
/// capabilities without one.
pub(super) fn capability_label(key: &str, description: &str) -> String {
    let description = description.trim();
    if !description.is_empty() {
        return description.to_owned();
    }
    capability(key)
}

/// Fallback when a capability declares no plain description: the action first,
/// then what it acts on, without a layer word (`admin`, `base`, `core`) or
/// repeated stems (`deliver`/`delivery`, `tenancy`/`tenant`).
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
    let mut target = Vec::new();
    for word in parts.iter().flat_map(|part| split(part)) {
        if word == verb || shares_stem(word, action) {
            continue;
        }
        if target
            .last()
            .is_some_and(|prev: &&str| shares_stem(prev, word))
        {
            target.pop();
        }
        target.push(word);
    }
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
