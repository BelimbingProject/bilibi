//! Legal holds as erasure and sweeps see them (ADR 05). The module that keeps
//! holds binds one [`HoldSource`]; [`Holds::acquire`] opens a session, bound
//! to the erasure or sweep grant it was acquired for, that holds the tenant's
//! hold guard until it is released, so a hold placed
//! meanwhile waits for the erasure or sweep to commit instead of racing it.
//! Reads ask only about the records in hand. With no source bound nothing can
//! be held.
use crate::{store::HandlerFuture, Cause, Erasure, People};
use bilibi_database::{Db, Error, Result};
use bilibi_module_registry::{RegistryError, Result as RegistryResult};
use bilibi_tenancy::{ReadClient, Scope};
use std::{
    collections::BTreeMap,
    sync::{Arc, OnceLock},
};
use tokio_postgres::Client;

/// Opens hold sessions; bound once by the module that keeps holds.
pub trait HoldSource: Send + Sync {
    fn session(&self, tenant: i64) -> Result<Box<dyn HoldSession>>;
}
/// One open guard over a tenant's holds.
pub trait HoldSession: Send + Sync {
    fn lock<'a>(&'a self, client: &'a Client) -> HandlerFuture<'a, ()>;
    fn unlock<'a>(&'a self, client: &'a Client) -> HandlerFuture<'a, ()>;
    /// Which of `persons` an active person hold, or a record hold on a
    /// contact, keeps: person ID → hold ID.
    /// Merged contacts are one person, so a hold on any of their records
    /// answers for all of them, whether it was placed before the merge or
    /// after.
    fn persons<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        persons: &'a [i64],
    ) -> HandlerFuture<'a, BTreeMap<i64, i64>>;
    /// Active record holds on `ids` of `kind`: record ID → hold ID.
    fn records<'a>(
        &'a self,
        client: &'a dyn ReadClient,
        kind: &'a str,
        ids: &'a [i64],
    ) -> HandlerFuture<'a, BTreeMap<i64, i64>>;
}

static SOURCE: OnceLock<Arc<dyn HoldSource>> = OnceLock::new();
pub fn bind_holds(source: Arc<dyn HoldSource>) -> RegistryResult<()> {
    SOURCE
        .set(source)
        .map_err(|_| RegistryError::Service("duplicate hold source".into()))
}

/// The holds one erasure or sweep must respect, guarded until
/// [`DbHoldGuard::release`]. A session is bound to the grant it was acquired for:
/// its tenant and person come from that sealed [`Erasure`], and every read
/// presents the grant again, so a session acquired for another tenant,
/// person or run fails closed (`Forbidden`) instead of answering for the
/// wrong holds.
pub struct Holds {
    session: Option<Arc<dyn HoldSession>>,
    tenant: i64,
    cause: Cause,
    people: Option<People>,
}
impl Holds {
    /// Opens the guard for `grant`, in `scope`'s tenant: the request's
    /// subject, whose person hold keeps every record, or no person for a sweep.
    pub async fn acquire<'a>(
        db: &'a mut Db,
        scope: &Scope,
        grant: &Erasure,
    ) -> Result<(Self, DbHoldGuard<'a>)> {
        grant.check(scope)?;
        let (session, guard) = open_db(db, grant.tenant()).await?;
        Ok((
            Self {
                session,
                tenant: grant.tenant(),
                cause: grant.cause(),
                people: grant.people().cloned(),
            },
            guard,
        ))
    }
    /// `Forbidden` unless `grant` is the one this session was acquired for.
    fn bound(&self, grant: &Erasure) -> Result<()> {
        if grant.tenant() == self.tenant
            && grant.cause() == self.cause
            && grant.people() == self.people.as_ref()
        {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
    /// The subject's person hold, on whichever of their records it names.
    pub async fn person_hold(
        &self,
        client: &dyn ReadClient,
        grant: &Erasure,
    ) -> Result<Option<i64>> {
        self.bound(grant)?;
        match (&self.session, &self.people) {
            (Some(session), Some(people)) => Ok(session
                .persons(client, &people.ids())
                .await?
                .into_values()
                .min()),
            _ => Ok(None),
        }
    }
    /// Which of `ids` of `kind` are held, by a record hold or by the subject's
    /// person hold: record ID → hold ID.
    pub async fn records(
        &self,
        client: &dyn ReadClient,
        grant: &Erasure,
        kind: &str,
        ids: &[i64],
    ) -> Result<BTreeMap<i64, i64>> {
        self.bound(grant)?;
        let Some(session) = &self.session else {
            return Ok(BTreeMap::new());
        };
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        if let Some(hold) = self.person_hold(client, grant).await? {
            return Ok(ids.iter().map(|id| (*id, hold)).collect());
        }
        session.records(client, kind, ids).await
    }
    /// Whether one record is held: its hold ID.
    pub async fn record(
        &self,
        client: &dyn ReadClient,
        grant: &Erasure,
        kind: &str,
        id: i64,
    ) -> Result<Option<i64>> {
        Ok(self.records(client, grant, kind, &[id]).await?.remove(&id))
    }
    /// Which of `persons` are held: person ID → hold ID. For a sweep that
    /// keeps everything about a held person.
    pub async fn persons(
        &self,
        client: &dyn ReadClient,
        grant: &Erasure,
        persons: &[i64],
    ) -> Result<BTreeMap<i64, i64>> {
        self.bound(grant)?;
        match &self.session {
            Some(session) if !persons.is_empty() => session.persons(client, persons).await,
            _ => Ok(BTreeMap::new()),
        }
    }
}

/// Record holds for a module's own retention of its records, outside any
/// erasure or sweep grant (Integration's payload pruning). It answers only
/// whether records are held, and is a type of its own, so it can never be
/// passed where an erasure expects [`Holds`].
pub struct RecordHolds {
    session: Option<Arc<dyn HoldSession>>,
}
impl RecordHolds {
    /// Opens the guard over `tenant`'s holds.
    pub async fn acquire(client: &mut Client, tenant: i64) -> Result<(Self, HoldGuard<'_>)> {
        let (session, guard) = open(client, tenant).await?;
        Ok((Self { session }, guard))
    }
    /// [`RecordHolds::acquire`] on the caller's unit of work: the guard holds
    /// `db`'s connection until [`DbHoldGuard::release`], so the work it guards
    /// keeps using that one connection instead of checking out a second.
    pub async fn acquire_db(db: &mut Db, tenant: i64) -> Result<(Self, DbHoldGuard<'_>)> {
        let (session, guard) = open_db(db, tenant).await?;
        Ok((Self { session }, guard))
    }
    /// Which of `ids` of `kind` a record hold names: record ID → hold ID.
    pub async fn records(
        &self,
        client: &dyn ReadClient,
        kind: &str,
        ids: &[i64],
    ) -> Result<BTreeMap<i64, i64>> {
        match &self.session {
            Some(session) if !ids.is_empty() => session.records(client, kind, ids).await,
            _ => Ok(BTreeMap::new()),
        }
    }
}

pub struct DbHoldGuard<'a> {
    db: &'a mut Db,
    session: Option<Arc<dyn HoldSession>>,
    nested_session: bool,
}

impl DbHoldGuard<'_> {
    pub fn db(&mut self) -> &mut Db {
        self.db
    }

    pub async fn client(&mut self) -> Result<&mut Client> {
        Ok(&mut **self.db.get_mut().await?)
    }

    pub async fn release(mut self) -> Result<()> {
        if let Some(session) = self.session.take() {
            let client = self.db.get().await?;
            session.unlock(client).await?;
            if !self.nested_session {
                self.db.discard();
            }
        }
        Ok(())
    }
}

impl Drop for DbHoldGuard<'_> {
    fn drop(&mut self) {
        if self.session.is_some() {
            self.db.discard();
        }
    }
}

async fn open_db(
    db: &mut Db,
    tenant: i64,
) -> Result<(Option<Arc<dyn HoldSession>>, DbHoldGuard<'_>)> {
    let session: Option<Arc<dyn HoldSession>> = SOURCE
        .get()
        .map(|source| source.session(tenant).map(Arc::from))
        .transpose()?;
    let nested_session = db.has_session_state();
    if session.is_some() {
        db.mark_session_state();
    }
    let guard = DbHoldGuard {
        db,
        session: session.clone(),
        nested_session,
    };
    if let Some(session) = &session {
        let client = guard.db.get().await?;
        session.lock(client).await?;
    }
    Ok((session, guard))
}

pub struct HoldGuard<'a> {
    client: &'a mut Client,
    session: Option<Arc<dyn HoldSession>>,
}

impl HoldGuard<'_> {
    pub fn client(&mut self) -> &mut Client {
        self.client
    }

    pub async fn release(mut self) -> Result<()> {
        if let Some(session) = &self.session {
            session.unlock(self.client).await?;
        }
        self.session = None;
        Ok(())
    }
}

impl Drop for HoldGuard<'_> {
    fn drop(&mut self) {
        if self.session.is_some() {
            self.client.__private_api_close();
        }
    }
}

async fn open(
    client: &mut Client,
    tenant: i64,
) -> Result<(Option<Arc<dyn HoldSession>>, HoldGuard<'_>)> {
    let session: Option<Arc<dyn HoldSession>> = SOURCE
        .get()
        .map(|source| source.session(tenant).map(Arc::from))
        .transpose()?;
    let guard = HoldGuard {
        client,
        session: session.clone(),
    };
    if let Some(session) = &session {
        session.lock(guard.client).await?;
    }
    Ok((session, guard))
}
