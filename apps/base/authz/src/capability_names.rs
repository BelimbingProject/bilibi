//! One plain name for each capability, the same on every screen that shows
//! it (Automation access, Data Mutations, a role's capability chips and
//! permission picker), so a name a reader sees on one page finds the same
//! capability on another.
use crate::Vocabulary;

impl Vocabulary {
    /// The plain name of `key`: its declared description
    /// (`CapabilityDefinition::describe`), else words built from the key.
    pub fn capability_name(&self, key: &str) -> String {
        let description = self
            .capabilities
            .get(key)
            .map_or("", |owned| owned.definition.description)
            .trim();
        if description.is_empty() {
            from_key(key)
        } else {
            description.to_owned()
        }
    }
}

/// Joins `words` into one sentence-case phrase: the first word capitalised,
/// "ai", "sso" and "id" in capitals.
fn phrase<'a>(words: impl Iterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for word in words.filter(|word| !word.is_empty()) {
        if !out.is_empty() {
            out.push(' ');
        }
        if ["ai", "sso", "id"]
            .iter()
            .any(|upper| word.eq_ignore_ascii_case(upper))
        {
            out.push_str(&word.to_ascii_uppercase());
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

/// For a capability without a description: the action first, then what it
/// acts on, without a layer word (`admin`, `base`, `core`) or repeated stems
/// (`deliver`/`delivery`, `tenancy`/`tenant`).
fn from_key(key: &str) -> String {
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
