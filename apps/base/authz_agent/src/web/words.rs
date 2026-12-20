//! Plain words for the keys the automation page lists: module ids, event
//! subscription ids, principal names, schedule work labels and stored rules
//! (a capability's name is `Vocabulary::capability_name`). The keys stay the
//! contract (agents, search); a reader sees these words.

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

/// The Access column and filter value: what the access is, and whether a
/// saved rule or the default decides it. A saved rule that does not take
/// effect reads by what a person gets, not by what was saved.
pub(super) fn access(rule: &str, granted: bool) -> &'static str {
    match (rule, granted) {
        ("clear", true) => "granted-default",
        ("clear", false) => "not-granted-default",
        (_, true) => "granted",
        (_, false) => "denied",
    }
}

/// The Access column and filter words, exactly the four a reader chooses from.
pub(super) fn access_word(rule: &str, granted: bool) -> &'static str {
    match access(rule, granted) {
        "granted" => "Granted",
        "denied" => "Denied",
        "granted-default" => "Granted (default)",
        _ => "Denied (default)",
    }
}
