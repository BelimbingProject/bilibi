//! Door read adapters and per-plan preview reservations.
use crate::{OperationClient, OperationFuture, Result};
use bilibi_tenancy::Scope;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Mutex,
};

pub type ReservedValues = BTreeSet<(String, String)>;
pub type PlanRowLock =
    for<'a> fn(&'a tokio_postgres::Transaction<'_>, &'a Scope, i64) -> OperationFuture<'a, ()>;
pub type PlanLock = Box<
    dyn for<'a> Fn(&'a tokio_postgres::Transaction<'_>, &'a Scope, i64) -> OperationFuture<'a, ()>
        + Send
        + Sync,
>;
type PlanLockKey = (&'static str, String, i64);
type PlanLocks = BTreeMap<PlanLockKey, PlanLock>;
type PreviewLinks = BTreeMap<(&'static str, i64), BTreeMap<i64, bool>>;

/// Whether a lock is on a row of `kind`: its group names the row, after any
/// ordering number (`3_person`) and before any subdivision, and the empty
/// group is the owner's own record.
fn locks_kind((owner, group, _): &PlanLockKey, kind: &str) -> bool {
    let group = group
        .split_once('_')
        .filter(|(order, _)| order.parse::<u8>().is_ok())
        .map_or(group.as_str(), |(_, row)| row);
    let row = match group.split('.').next() {
        Some("") | None => owner.rsplit('/').next(),
        row => row,
    };
    row == Some(kind)
}

#[derive(Default)]
pub struct PreviewReservations<'a> {
    pub(crate) prior: Option<&'a ReservedValues>,
    pub(crate) added: Mutex<BTreeMap<(String, String), bool>>,
    pub(crate) rows: Mutex<PlanLocks>,
    /// The locks the step being previewed reserved; `true` when it was the
    /// first to.
    pub(crate) plan_locks_touched: Mutex<BTreeMap<PlanLockKey, bool>>,
    pub(crate) account_credentials: Mutex<BTreeSet<(i64, i64)>>,
    pub(crate) account_credentials_touched: std::sync::atomic::AtomicBool,
    pub(crate) links: Mutex<PreviewLinks>,
}

impl PreviewReservations<'_> {
    pub(crate) fn take_plan_locks_touched(&self) -> bool {
        let mut touched = self
            .plan_locks_touched
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        !std::mem::take(&mut *touched).is_empty()
    }
    /// Drop the locks this step was first to reserve on `created`, records that
    /// exist only in this rolled-back preview: nobody else can hold them, and
    /// commit would look for rows that are not there.
    pub(crate) fn forget_locks_on(&self, created: &[(&str, i64)]) {
        let mut touched = self
            .plan_locks_touched
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        touched.retain(|key, first| {
            let forget = *first
                && created
                    .iter()
                    .any(|(kind, id)| *id == key.2 && locks_kind(key, kind));
            if forget {
                rows.remove(key);
            }
            !forget
        });
    }
    pub(crate) fn take_account_credentials_touched(&self) -> bool {
        self.account_credentials_touched
            .swap(false, std::sync::atomic::Ordering::AcqRel)
    }
    pub(crate) fn take_account_credentials(&self) -> Result<Vec<(i64, i64)>> {
        let mut guard = self
            .account_credentials
            .lock()
            .map_err(|_| bilibi_database::Error::Internal)?;
        Ok(std::mem::take(&mut *guard).into_iter().collect())
    }
    pub(crate) async fn lock_rows(
        self,
        tx: &tokio_postgres::Transaction<'_>,
        scope: &Scope,
        owner: &str,
    ) -> Result<()> {
        for ((module, _, id), lock) in self
            .rows
            .into_inner()
            .map_err(|_| bilibi_database::Error::Internal)?
        {
            if module == owner {
                lock(tx, scope, id).await?;
            }
        }
        Ok(())
    }
    fn reserve(&self, namespace: &str, value: &str, explicit_code: bool) -> bool {
        let key = (namespace.to_owned(), value.to_owned());
        if explicit_code && self.prior.is_some_and(|prior| prior.contains(&key)) {
            return false;
        }
        let mut added = self
            .added
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let std::collections::btree_map::Entry::Vacant(entry) = added.entry(key) {
            entry.insert(explicit_code);
            true
        } else {
            false
        }
    }
}

// Reviewed previews retain the actual transaction behind the read adapter.
// This is deliberately not GenericClient, so the blanket read implementation
// cannot erase its transaction provenance.
pub(crate) struct TransactionRead<'a, 'b, 'c>(
    pub(crate) &'a tokio_postgres::Transaction<'b>,
    pub(crate) &'c PreviewReservations<'c>,
);
impl bilibi_tenancy::ProofClient for TransactionRead<'_, '_, '_> {
    fn query_opt<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [&'a (dyn tokio_postgres::types::ToSql + Sync)],
    ) -> bilibi_tenancy::ProofFuture<'a, Option<tokio_postgres::Row>> {
        Box::pin(async move { Ok(self.0.query_opt(sql, params).await?) })
    }
}
impl bilibi_tenancy::ReadClient for TransactionRead<'_, '_, '_> {
    fn query<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [&'a (dyn tokio_postgres::types::ToSql + Sync)],
    ) -> bilibi_tenancy::ProofFuture<'a, Vec<tokio_postgres::Row>> {
        Box::pin(async move { Ok(self.0.query(sql, params).await?) })
    }
}
impl OperationClient for TransactionRead<'_, '_, '_> {
    fn sql_client(&self) -> bilibi_tenancy::ProofFuture<'_, &tokio_postgres::Client> {
        Box::pin(async move { Ok(self.0.client()) })
    }
    fn transaction(&self) -> Option<&tokio_postgres::Transaction<'_>> {
        Some(self.0)
    }
    fn reserve_preview_value(&self, namespace: &'static str, value: &str) -> bool {
        self.1.reserve(namespace, value, false)
    }
    fn preview_value_reserved(&self, namespace: &'static str, value: &str) -> bool {
        self.1
            .added
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&(namespace.to_owned(), value.to_owned()))
    }
    fn reserve_plan_row(&self, kind: &'static str, id: i64, lock: PlanRowLock) {
        self.reserve_plan_lock(kind, String::new(), id, Box::new(lock));
    }
    fn reserve_plan_lock(&self, owner: &'static str, group: String, id: i64, lock: PlanLock) {
        let key = (owner, group, id);
        let first = self
            .1
            .rows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone(), lock)
            .is_none();
        self.1
            .plan_locks_touched
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key)
            .or_insert(first);
    }
    fn reserve_account_credentials(&self, tenant: i64, user: i64) {
        self.1
            .account_credentials_touched
            .store(true, std::sync::atomic::Ordering::Release);
        self.1
            .account_credentials
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((tenant, user));
    }
    fn preview_links(&self, kind: &'static str, source: i64) -> BTreeMap<i64, bool> {
        self.1
            .links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(kind, source))
            .cloned()
            .unwrap_or_default()
    }
    fn set_preview_link(&self, kind: &'static str, source: i64, target: i64, linked: bool) {
        self.1
            .links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry((kind, source))
            .or_default()
            .insert(target, linked);
    }
    fn reserve_explicit_preview_code(&self, namespace: &'static str, value: &str) -> bool {
        self.1.reserve(namespace, value, true)
    }
}

/// The connection-free read facade used before a handler issues SQL.
pub(crate) struct UnitRead<'a> {
    read: bilibi_tenancy::UnitRead<'a>,
}

impl<'a> UnitRead<'a> {
    pub(crate) fn new(db: &'a bilibi_database::Db) -> Self {
        Self {
            read: bilibi_tenancy::UnitRead(db),
        }
    }
}

impl bilibi_tenancy::ProofClient for UnitRead<'_> {
    fn query_opt<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [&'a (dyn tokio_postgres::types::ToSql + Sync)],
    ) -> bilibi_tenancy::ProofFuture<'a, Option<tokio_postgres::Row>> {
        bilibi_tenancy::ProofClient::query_opt(&self.read, sql, params)
    }
}

impl bilibi_tenancy::ReadClient for UnitRead<'_> {
    fn query<'a>(
        &'a self,
        sql: &'a str,
        params: &'a [&'a (dyn tokio_postgres::types::ToSql + Sync)],
    ) -> bilibi_tenancy::ProofFuture<'a, Vec<tokio_postgres::Row>> {
        bilibi_tenancy::ReadClient::query(&self.read, sql, params)
    }
}

impl OperationClient for UnitRead<'_> {
    fn sql_client(&self) -> bilibi_tenancy::ProofFuture<'_, &tokio_postgres::Client> {
        Box::pin(async move { Ok(&**self.read.0.get().await?) })
    }
    fn unit(&self) -> Option<&bilibi_database::Db> {
        Some(self.read.0)
    }
}
