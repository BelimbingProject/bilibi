//! Rows of the consent grids: what each column shows and how it is searched and ordered.
use super::words;

/// One shared schedule as the grid shows and orders it.
pub(super) struct ScheduleRow {
    pub(super) key: String,
    pub(super) name: String,
    pub(super) task: String,
    pub(super) owner: String,
    task_raw: String,
    owner_raw: String,
}

impl ScheduleRow {
    pub(super) fn new(key: &str, name: &str, task: &str, owner: &str) -> Self {
        Self {
            key: key.to_owned(),
            name: name.to_owned(),
            task: words::work(task, owner),
            owner: words::module(owner),
            task_raw: task.to_owned(),
            owner_raw: owner.to_owned(),
        }
    }

    pub(super) fn matches(&self, search: &str) -> bool {
        search.is_empty()
            || [
                &self.name,
                &self.task,
                &self.owner,
                &self.task_raw,
                &self.owner_raw,
            ]
            .iter()
            .any(|value| value.to_lowercase().contains(search))
    }

    pub(super) fn sort_key(&self, key: &str) -> &str {
        match key {
            "task" => &self.task,
            "owner" => &self.owner,
            _ => &self.name,
        }
    }
}

/// One event subscription as the grid shows and orders it.
pub(super) struct EventRow {
    pub(super) key: String,
    pub(super) subscriber: String,
    pub(super) events: String,
    pub(super) owner: String,
    owner_raw: String,
    events_raw: Vec<String>,
}

impl EventRow {
    pub(super) fn new(key: &str, events: Vec<String>, owner: &str) -> Self {
        Self {
            key: key.to_owned(),
            subscriber: words::subscription(key),
            events: events.join(", "),
            owner: words::module(owner),
            owner_raw: owner.to_owned(),
            events_raw: events,
        }
    }

    pub(super) fn matches(&self, search: &str) -> bool {
        search.is_empty()
            || [
                &self.key,
                &self.subscriber,
                &self.events,
                &self.owner,
                &self.owner_raw,
            ]
            .iter()
            .any(|value| value.to_lowercase().contains(search))
            || self
                .events_raw
                .iter()
                .any(|event| event.to_lowercase().contains(search))
    }

    pub(super) fn sort_key(&self, key: &str) -> &str {
        match key {
            "events" => &self.events,
            "owner" => &self.owner,
            _ => &self.subscriber,
        }
    }
}
