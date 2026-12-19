use std::{collections::BTreeMap, future::Future};

tokio::task_local! {
    static WORDS: FieldLabels;
}

#[derive(Clone, Debug, Default)]
pub struct FieldLabels(pub BTreeMap<String, String>);

impl FieldLabels {
    /// Whether an enclosing `FieldLabels::during` scope is already active on
    /// this task.
    pub fn is_active() -> bool {
        WORDS.try_with(|_| ()).is_ok()
    }

    /// Runs `render` with these labels. A plain function, not an `async fn`,
    /// so `render` is held once rather than twice (#965).
    pub fn during<F: Future>(&self, render: F) -> impl Future<Output = F::Output> {
        WORDS.scope(self.clone(), render)
    }

    /// The same scoped label that shared record fields and columns render.
    pub fn resolve(identity: &str, default: &str) -> String {
        field_label(identity, default)
    }
}

pub(crate) fn field_label(identity: &str, default: &str) -> String {
    WORDS
        .try_with(|words| words.0.get(identity).cloned())
        .ok()
        .flatten()
        .unwrap_or_else(|| default.to_owned())
}
