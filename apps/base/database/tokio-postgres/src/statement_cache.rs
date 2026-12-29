//! Bilibi's addition: the statements a connection has already prepared from a query string.
use crate::Statement;
use std::collections::HashMap;

/// The most statements one connection keeps. Each costs PostgreSQL about 50 KB, and SQL built at run time could
/// otherwise add to them without end.
const MOST: usize = 512;

#[derive(Default)]
pub struct StatementCache {
    statements: HashMap<Box<str>, (Statement, u64)>,
    /// Counts uses, to tell which statement was used longest ago.
    uses: u64,
}

impl StatementCache {
    pub fn get(&mut self, query: &str) -> Option<Statement> {
        let (statement, used) = self.statements.get_mut(query)?;
        self.uses += 1;
        *used = self.uses;
        Some(statement.clone())
    }

    /// Keeps `statement` and hands back those it replaces. Dropping one sends its close to the server, which the
    /// caller does after it lets go of the lock.
    pub fn insert(&mut self, query: &str, statement: &Statement) -> [Option<Statement>; 2] {
        let mut oldest = None;
        if self.statements.len() >= MOST && !self.statements.contains_key(query) {
            let query = self
                .statements
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(query, _)| query.clone());
            oldest = query.and_then(|query| self.statements.remove(&query));
        }
        self.uses += 1;
        let same = self
            .statements
            .insert(query.into(), (statement.clone(), self.uses));
        [oldest, same].map(|entry| entry.map(|(statement, _)| statement))
    }

    /// Empties the cache, handing back its statements to drop.
    pub fn take(&mut self) -> Self {
        std::mem::take(self)
    }
}
