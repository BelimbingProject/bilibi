//! Action IDs belong to one mounted browser instance, including its resumed
//! socket. Retain small outcomes, never rendered records or submitted values.
use bilibi_database::{Error, Result};
use serde_json::Value;
use std::collections::VecDeque;

#[derive(Clone)]
pub(super) struct Answer {
    pub notice: Value,
    pub redirect: Option<String>,
}

struct Action {
    id: u64,
    input: u64,
    answer: Option<Answer>,
}

#[derive(Default)]
pub(super) struct Receipts {
    recent: VecDeque<Action>,
    through: Option<u64>,
}

impl Receipts {
    pub(super) fn begin(
        &mut self,
        id: Option<u64>,
        target: &str,
        payload: &Value,
        retry: bool,
    ) -> Result<Option<Answer>> {
        let Some(id) = id else {
            return if retry { Err(Error::Invalid) } else { Ok(None) };
        };
        let input = super::digest(&[target, &payload.to_string()]);
        if let Some(previous) = self.recent.iter().find(|entry| entry.id == id) {
            if previous.input != input {
                return Err(Error::Invalid);
            }
            return previous.answer.clone().map(Some).ok_or_else(|| {
                Error::Refused(
                    "Check the record and reload the page if you still need to save.".into(),
                )
            });
        }
        // IDs increase throughout the document. A late copy must never run
        // again after its answer leaves the window.
        if retry || self.through.is_some_and(|last| id <= last) {
            return Err(Error::Refused(
                "Check the record and reload the page if you still need to save.".into(),
            ));
        }
        if self.recent.len() == 32 {
            if let Some(old) = self.recent.pop_front() {
                self.through = Some(old.id.max(self.through.unwrap_or_default()));
            }
        }
        self.recent.push_back(Action {
            id,
            input,
            answer: None,
        });
        Ok(None)
    }

    pub(super) fn finish(&mut self, id: Option<u64>, messages: &[Value]) {
        if let Some(action) = self.recent.back_mut().filter(|a| Some(a.id) == id) {
            action.answer = Some(Answer {
                notice: messages
                    .first()
                    .map(|m| m["notice"].clone())
                    .unwrap_or_default(),
                redirect: messages
                    .iter()
                    .find_map(|m| m["redirect"].as_str().map(str::to_owned)),
            });
        }
    }
}
