use std::collections::BTreeSet;

// Bound the request before allocating or scanning it for every candidate.
const MAX_QUERY_CHARS: usize = 255;
pub const MAX_QUERY_WORDS: usize = 32;

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

pub fn tokens(text: &str) -> BTreeSet<String> {
    stemmed(words(&text.to_lowercase()))
}

fn stemmed<'a>(words: impl Iterator<Item = &'a str>) -> BTreeSet<String> {
    words
        .filter(|word| {
            ![
                "a", "an", "the", "of", "for", "to", "in", "on", "and", "or", "by", "with", "my",
                "me", "i", "please",
            ]
            .contains(word)
        })
        .map(stem)
        .collect()
}
/// Words that carry no meaning in a request ("who can sign in"). Only a request
/// drops them: an operation or guide may still hold them.
const FILLER: &[&str] = &[
    "what", "which", "who", "whom", "whose", "when", "where", "how", "is", "are", "was", "were",
    "be", "been", "am", "does", "did", "have", "has", "had", "can", "could", "will", "would", "we",
    "us", "our", "you", "your", "he", "she", "his", "her", "they", "them", "their", "this", "that",
    "these", "those", "there",
];

pub struct Request<'a> {
    text: &'a str,
    original: Vec<String>,
    without_courtesy: Vec<String>,
    terms: BTreeSet<String>,
}

pub fn request(text: &str) -> Request<'_> {
    let lowercase = text
        .chars()
        .take(MAX_QUERY_CHARS)
        .collect::<String>()
        .to_lowercase();
    let original: Vec<_> = words(&lowercase).take(MAX_QUERY_WORDS).collect();
    let phrase = original.strip_prefix(&["please"]).unwrap_or(&original);
    let phrase = match phrase {
        ["can" | "could" | "will" | "would", "you", rest @ ..] => rest,
        _ => phrase,
    };
    let phrase = phrase.strip_prefix(&["please"]).unwrap_or(phrase);
    let phrase = phrase.strip_suffix(&["please"]).unwrap_or(phrase);
    let without_courtesy = if phrase.len() < original.len() {
        phrase.iter().copied().map(str::to_owned).collect()
    } else {
        Vec::new()
    };
    let mut terms = stemmed(original.iter().copied());
    let filler: BTreeSet<String> = FILLER.iter().map(|word| stem(word)).collect();
    if !terms.is_subset(&filler) {
        terms.retain(|word| !filler.contains(word));
    }
    Request {
        text,
        original: original.into_iter().map(str::to_owned).collect(),
        without_courtesy,
        terms,
    }
}

/// Higher variants outrank any number of partial word matches.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub enum Match {
    Partial,
    Phrase,
    Title,
    Key,
}

pub fn rank(
    query: &Request<'_>,
    key: &str,
    title: &str,
    keywords: &[&str],
    summary: &str,
    body: Option<&str>,
) -> Option<(Match, u64, bool)> {
    let exact = |field: &str| {
        let field = field.to_lowercase();
        let same_words = |phrase: &[String]| {
            !phrase.is_empty() && words(&field).eq(phrase.iter().map(String::as_str))
        };
        same_words(&query.original) || same_words(&query.without_courtesy)
    };
    let kind = if query.text == key {
        Match::Key
    } else if exact(title) {
        Match::Title
    } else if keywords
        .iter()
        .any(|keyword| keyword.contains(char::is_whitespace) && exact(keyword))
    {
        Match::Phrase
    } else {
        Match::Partial
    };
    if query.terms.is_empty() {
        return Some((kind, 0, false));
    }
    let score = score(&query.terms, key, title, keywords, summary, body);
    if score == 0 {
        return None;
    }
    let contains_phrase = if kind == Match::Partial {
        let contains = |field: &str| {
            let field = field.to_lowercase();
            let phrase: Vec<_> = words(&field).collect();
            phrase.len() > 1
                && query
                    .original
                    .windows(phrase.len())
                    .any(|part| part == phrase)
        };
        contains(title)
            || keywords
                .iter()
                .any(|keyword| keyword.contains(char::is_whitespace) && contains(keyword))
    } else {
        false
    };
    Some((kind, score, contains_phrase))
}

fn stem(word: &str) -> String {
    let mut word = word.to_owned();
    let len = word.chars().count();
    if len > 4 && word.ends_with("ies") {
        word.truncate(word.len() - 3);
        word.push('y');
    } else if len > 4
        && ["sses", "uses", "xes", "ches", "shes"]
            .iter()
            .any(|s| word.ends_with(s))
    {
        word.truncate(word.len() - 2);
    } else if len > 3 && word.ends_with('s') && !word.ends_with("ss") && !word.ends_with("us") {
        word.pop();
    }
    if word.chars().count() > 5 && word.ends_with("ing") {
        word.truncate(word.len() - 3);
    }
    if word.chars().count() > 3 && word.ends_with('e') {
        word.pop();
    }
    word
}
/// Integer scores avoid float ordering; each field scores a query token once,
/// preferring exact word matches in the key or title and multi-token coverage over loose
/// description or single-word repeated matches. A keyword of several words is an
/// everyday phrase ("take away access") and counts as part of the title.
fn score(
    query: &BTreeSet<String>,
    key: &str,
    title: &str,
    keywords: &[&str],
    summary: &str,
    body: Option<&str>,
) -> u64 {
    let key_tokens = tokens(key);
    let (phrases, words): (Vec<&str>, Vec<&str>) = keywords
        .iter()
        .partition(|keyword| keyword.contains(char::is_whitespace));
    let title_tokens = tokens(&format!("{title} {}", phrases.join(" ")));
    let keyword_tokens = tokens(&words.join(" "));
    let summary_tokens = tokens(summary);
    let body_tokens = body.map(tokens).unwrap_or_default();
    let fields = [
        (&key_tokens, 8u64, 3u64),
        (&title_tokens, 6, 2),
        (&keyword_tokens, 4, 1),
        (&summary_tokens, 2, 0),
        (&body_tokens, 1, 0),
    ];
    let mut total = 0u64;
    let mut matched_any = 0u64;
    let mut matched_identity = 0u64;
    for q in query {
        let mut token_matched = false;
        let can_prefix = q.chars().count() >= 3;
        for (field_tokens, exact_weight, prefix_weight) in &fields {
            if field_tokens.contains(q) {
                total += exact_weight;
                token_matched = true;
            } else if *prefix_weight > 0
                && can_prefix
                && field_tokens.iter().any(|t| t.starts_with(q.as_str()))
            {
                total += prefix_weight;
                token_matched = true;
            }
        }
        if token_matched {
            matched_any += 1;
            if key_tokens.contains(q) || title_tokens.contains(q) {
                matched_identity += 1;
            }
        }
    }
    if matched_any == 0 {
        return 0;
    }
    total += matched_any * 8;
    let query_len = query.len() as u64;
    if query_len > 1 && matched_any == query_len {
        total += 12;
        if matched_identity == query_len {
            total += 12;
        }
    }
    // A guide whose key or title covers every query term is the topic overview
    // an agent should read ahead of individual operations.
    if body.is_some() && matched_identity == query_len {
        total += 10;
    }
    total
}
