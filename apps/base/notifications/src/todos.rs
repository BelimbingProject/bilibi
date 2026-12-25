//! One live worklist for the shell and agent reads. Owners enforce eligibility
//! before filtering, counting or disclosing any values.
use super::{local_path, NotificationBoundary};
use bilibi_database::{Db, Error, Result};
use bilibi_security::Scope;
use jiff::Timestamp;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, future::Future, pin::Pin, sync::Arc};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoRole {
    Decide,
    Do,
    Watch,
}

#[derive(Clone, Copy, Default)]
pub struct TodoQuery {
    pub company_id: Option<i64>,
    pub role: Option<TodoRole>,
    /// Inclusive, when the work first became pending.
    pub since: Option<Timestamp>,
    /// The closed bell needs no previews, totals or watch groups.
    pub counts_only: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TodoAmount {
    pub currency: String,
    pub value: Decimal,
}

#[derive(Clone, Debug, Serialize)]
pub struct TodoStep {
    pub operation: &'static str,
    pub input: serde_json::Value,
}

#[derive(Clone, Debug)]
pub struct TodoItem {
    pub title: String,
    pub url: String,
    pub record_kind: String,
    pub record_id: String,
    pub company_id: Option<i64>,
    pub reason: String,
    pub amount: Option<TodoAmount>,
    pub due_at: Option<Timestamp>,
    pub since: Timestamp,
    /// A proposed action, never permission to execute it.
    pub next: Option<TodoStep>,
}

/// Return all counted items (up to 99) for automatic totals and ranking,
/// or an ordered preview with owner-computed aggregates. Watch is summary only.
#[derive(Default)]
pub struct TodoBatch {
    pub items: Vec<TodoItem>,
    pub count: usize,
    pub more: bool,
    pub totals: BTreeMap<String, Decimal>,
    pub oldest_due: Option<Timestamp>,
    pub see_all: Option<String>,
}

pub struct TodoList {
    pub key: &'static str,
    pub label: &'static str,
    pub role: TodoRole,
    pub items: Vec<TodoItem>,
    pub count: usize,
    pub more: bool,
    pub totals: BTreeMap<String, Decimal>,
    pub oldest_due: Option<Timestamp>,
    pub see_all: Option<String>,
}

pub struct TodoRead {
    pub lists: Vec<TodoList>,
    pub skipped: Vec<&'static str>,
    pub denied: Vec<&'static str>,
    pub count: usize,
    pub more: bool,
    pub now: Timestamp,
}

pub type TodoFuture<'a> = Pin<Box<dyn Future<Output = Result<TodoBatch>> + Send + 'a>>;
pub trait TodoSource: Send + Sync {
    fn key(&self) -> &'static str;
    fn label(&self) -> &'static str;
    fn role(&self) -> TodoRole;
    fn read<'a>(&'a self, db: &'a mut Db, scope: &'a Scope, query: TodoQuery) -> TodoFuture<'a>;
}

impl TodoBatch {
    fn group(mut self, source: &dyn TodoSource, query: TodoQuery) -> Result<TodoList> {
        if self.count > 99
            || self.items.len() > self.count
            || self.see_all.as_deref().is_some_and(|url| !local_path(url))
            || self.items.iter().any(|item| {
                !local_path(&item.url)
                    || query
                        .company_id
                        .is_some_and(|id| item.company_id != Some(id))
                    || query.since.is_some_and(|since| item.since < since)
            })
        {
            return Err(Error::Invalid);
        }
        if source.role() == TodoRole::Watch {
            if self.see_all.is_none() && (self.count > 0 || self.more) {
                return Err(Error::Invalid);
            }
            self.items.clear();
        } else if !query.counts_only {
            self.items
                .sort_by_key(|item| (item.due_at.is_none(), item.due_at, item.since));
            if self.items.len() == self.count {
                self.oldest_due = self.items.first().and_then(|i| i.due_at);
                self.totals.clear();
                for amount in self.items.iter().filter_map(|i| i.amount.as_ref()) {
                    let sum = self.totals.entry(amount.currency.clone()).or_default();
                    *sum = sum.checked_add(amount.value).ok_or(Error::Invalid)?;
                }
            }
            self.items.truncate(5);
        }
        Ok(TodoList {
            key: source.key(),
            label: source.label(),
            role: source.role(),
            count: self.count,
            more: self.more,
            items: self.items,
            oldest_due: self.oldest_due,
            totals: self.totals,
            see_all: self.see_all,
        })
    }
}

impl NotificationBoundary {
    pub fn register_todos(
        &self,
        source: Arc<dyn TodoSource>,
    ) -> bilibi_module_registry::Result<()> {
        use bilibi_module_registry::RegistryError;
        let mut sources = self
            .todo_sources
            .write()
            .map_err(|_| RegistryError::Service("to-do sources poisoned".into()))?;
        let key = source.key();
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_'))
            || source.label().trim().is_empty()
            || sources.iter().any(|s| s.key() == key)
        {
            return Err(RegistryError::Service(format!(
                "invalid or duplicate to-do source {key}"
            )));
        }
        sources.push(source);
        Ok(())
    }

    pub async fn todos(&self, db: &mut Db, scope: &Scope, query: TodoQuery) -> Result<TodoRead> {
        let sources = self
            .todo_sources
            .read()
            .map_err(|_| Error::Internal)?
            .clone();
        let now = Timestamp::now();
        let mut read = TodoRead {
            lists: vec![],
            skipped: vec![],
            denied: vec![],
            count: 0,
            more: false,
            now,
        };
        for source in sources {
            let watch = source.role() == TodoRole::Watch;
            if (query.counts_only && watch) || query.role.is_some_and(|r| r != source.role()) {
                continue;
            }
            match source
                .read(db, scope, query)
                .await
                .and_then(|batch| batch.group(&*source, query))
            {
                Ok(list) => {
                    if !watch {
                        read.count += list.count;
                        read.more |= list.more;
                    }
                    if list.count > 0 || list.more {
                        read.lists.push(list);
                    }
                }
                Err(Error::Forbidden | Error::Unauthorized) => read.denied.push(source.label()),
                Err(error) => {
                    bilibi_module_registry::server_log!(
                        Warning,
                        "To-do source {} failed: {error}",
                        source.key()
                    );
                    read.skipped.push(source.label());
                }
            }
        }
        read.lists.sort_by_key(|list| {
            let rank = match (list.role, list.oldest_due) {
                (TodoRole::Watch, _) => 4,
                (TodoRole::Decide, Some(d)) if d <= now => 0,
                (TodoRole::Do, Some(d)) if d <= now => 1,
                (_, Some(_)) => 2,
                (_, None) => 3,
            };
            (
                rank,
                list.oldest_due,
                list.role != TodoRole::Decide,
                list.key,
            )
        });
        Ok(read)
    }
}
