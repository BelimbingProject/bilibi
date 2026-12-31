//! What a person types before a deletion that cannot be undone: "permanently
//! delete Jane Tan". The page attaches what was typed to the request's scope
//! ([`Scope::presenting_deletion_phrase`]) and the owner checks it where it
//! writes ([`Scope::confirm_deletion`]). It is never an operation's input, so
//! no record, receipt or log keeps it.
use crate::{Channel, Scope};
use bilibi_database::Error;

/// How a refusal of something an AI connection can never do begins. Base Agent
/// API then sends the AI to its person instead of asking it to try again.
pub const ONLY_A_PERSON: &str = "Only a person can";

/// The words to type for `name`, as the page shows them.
pub fn deletion_phrase(name: &str) -> String {
    let mut phrase = String::from("permanently delete");
    for word in name.split_whitespace() {
        phrase.push(' ');
        phrase.push_str(word);
    }
    phrase
}

/// Letter case, spacing and the curly marks a phone types instead of the plain
/// ones make no difference. `assets/confirm_phrase.js` compares the same way.
fn plain(text: &str) -> String {
    let text = text
        .replace(['\u{2018}', '\u{2019}'], "'")
        .replace(['\u{201c}', '\u{201d}'], "\"")
        .to_lowercase();
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `typed` is the phrase for `name`.
fn matches(name: &str, typed: &str) -> bool {
    plain(typed) == plain(&deletion_phrase(name))
}

/// What the person typed. Its `Debug` never shows the value: it names the
/// thing being deleted.
#[derive(Clone)]
pub(crate) struct TypedPhrase(String);
impl std::fmt::Debug for TypedPhrase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TypedPhrase([redacted])")
    }
}

/// Why a permanent deletion is not confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeletionRefusal {
    /// An AI connection, a queued job or a system principal is acting.
    NotAPerson,
    /// The phrase is missing or different; holds the one to type.
    Phrase(String),
}
impl From<DeletionRefusal> for Error {
    fn from(refusal: DeletionRefusal) -> Self {
        Self::Refused(match refusal {
            DeletionRefusal::NotAPerson => format!(
                "{ONLY_A_PERSON} confirm a permanent deletion. Ask them to open it in Bilibi and type the phrase shown there."
            ),
            DeletionRefusal::Phrase(phrase) => {
                format!("The text does not match “{phrase}”.")
            },
        })
    }
}

impl Scope {
    /// Attaches what the person typed into the page's confirmation box.
    #[must_use]
    pub fn presenting_deletion_phrase(mut self, typed: &str) -> Self {
        self.deletion_phrase =
            (typed.len() <= 4096).then(|| Box::new(TypedPhrase(typed.to_owned())));
        self
    }
    /// Whether a person is acting in the browser, themselves: never an AI
    /// connection (its review cards included), a queued job or a system
    /// principal.
    pub fn person_acting(&self) -> bool {
        self.agent().is_none()
            && !self.is_ai_connection()
            && self.principal().is_none()
            && self.channel() == Channel::Web
    }
    /// The server's check before a deletion that cannot be undone: a person is
    /// acting and typed the phrase naming `name`. Call it where the owner
    /// writes, before a 2FA check spends the person's code.
    pub fn confirm_deletion(&self, name: &str) -> std::result::Result<(), DeletionRefusal> {
        if !self.person_acting() {
            return Err(DeletionRefusal::NotAPerson);
        }
        match &self.deletion_phrase {
            Some(typed) if matches(name, &typed.0) => Ok(()),
            _ => Err(DeletionRefusal::Phrase(deletion_phrase(name))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_spacing_and_curly_marks_do_not_matter() {
        assert_eq!(
            deletion_phrase(" Jane  Tan "),
            "permanently delete Jane Tan"
        );
        for typed in [
            "permanently delete Jane Tan",
            "  Permanently  DELETE jane tan ",
        ] {
            assert!(matches("Jane Tan", typed));
        }
        assert!(matches(
            "Siti O'Brien",
            "permanently delete siti o\u{2019}brien"
        ));
    }

    #[test]
    fn another_or_partial_phrase_is_refused() {
        for typed in [
            "",
            "Jane Tan",
            "permanently delete",
            "permanently delete Jane",
            "permanently delete Jane Tang",
            "permanentlydelete Jane Tan",
            "delete Jane Tan",
        ] {
            assert!(!matches("Jane Tan", typed), "{typed}");
        }
    }
}
