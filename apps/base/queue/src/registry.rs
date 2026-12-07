//! Immutable contributed workers. Transport policy belongs to trusted owner code.
use crate::execution::{EndingBinding, ENDINGS};
use bilibi_database::{Error, Result};
use bilibi_module_registry::{Catalog, Consumer, Entry, RegistryError};
use serde_json::Value;
use std::collections::BTreeMap;

pub const WORKERS: &str = "base/queue.workers";
pub const TENANT_FIFO: &str = "base/queue.tenant-fifo";

pub struct TenantFifo(pub fn(&Value) -> Result<i64>);

inventory::submit! { Consumer::new::<TenantFifo>(TENANT_FIFO, "base/queue", |_| Ok(())) }

/// What Queue does to a non-running AI-queued job of this worker when the
/// tenant turns AI Connect off. Every worker declares its choice explicitly so
/// no owner ends up with stuck held jobs and no way to resume them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnAiTenantOff {
    /// Move the job to `held` until its starter resumes or cancels it in the
    /// browser. Use only when the owner surfaces the held state and offers a
    /// browser Resume action.
    Hold,
    /// Cancel the job with failure code `ai_tenant_off` in the switch-off
    /// transaction so the owner's `EndingBinding` or stopped state runs.
    Cancel,
    /// Leave the job alone (for system-only workers that AI cannot queue, or
    /// workers that must finish once queued).
    Finish,
}

/// Validator must enforce the owner's argument allowlist and business types.
/// Arguments must contain references, never credentials or secret payloads.
/// Execution is at least once; owners must make business effects idempotent.
#[derive(Clone, Copy)]
pub struct Worker {
    pub max_attempts: i32,
    pub validate: fn(Value) -> Result<Value>,
    pub on_ai_tenant_off: OnAiTenantOff,
}
#[derive(Clone, Copy)]
pub struct RegisteredWorker {
    pub id: &'static str,
    pub module: &'static str,
    pub definition: &'static Worker,
}
pub struct Workers {
    workers: BTreeMap<&'static str, RegisteredWorker>,
    /// Workers whose owner is told when a job ends without finishing.
    told: Vec<String>,
    /// Workers whose AI-queued jobs move to `held` when AI Connect turns off.
    ai_hold_workers: Vec<String>,
    /// Workers whose AI-queued jobs are cancelled when AI Connect turns off.
    ai_cancel_workers: Vec<String>,
    tenant_fifo: BTreeMap<&'static str, &'static TenantFifo>,
}
impl Workers {
    pub fn from_catalog(catalog: &Catalog) -> bilibi_module_registry::Result<Self> {
        let entries = catalog.entries::<Worker>(WORKERS)?;
        validate(entries)?;
        let mut tenant_fifo = BTreeMap::new();
        for entry in catalog.entries::<TenantFifo>(TENANT_FIFO)? {
            if !entries.iter().any(|worker| {
                worker.id == entry.id && worker.provenance.module == entry.provenance.module
            }) {
                return Err(RegistryError::Contribution(format!(
                    "invalid tenant FIFO worker {}",
                    entry.id
                )));
            }
            tenant_fifo.insert(entry.id, entry.get::<TenantFifo>()?);
        }
        let workers: BTreeMap<&'static str, RegisteredWorker> = entries
            .iter()
            .map(|entry| {
                Ok((
                    entry.id,
                    RegisteredWorker {
                        id: entry.id,
                        module: entry.provenance.module,
                        definition: entry.get::<Worker>()?,
                    },
                ))
            })
            .collect::<bilibi_module_registry::Result<_>>()?;
        let ai_hold_workers = workers
            .values()
            .filter(|w| w.definition.on_ai_tenant_off == OnAiTenantOff::Hold)
            .map(|w| w.id.to_owned())
            .collect();
        let ai_cancel_workers = workers
            .values()
            .filter(|w| w.definition.on_ai_tenant_off == OnAiTenantOff::Cancel)
            .map(|w| w.id.to_owned())
            .collect();
        Ok(Self {
            tenant_fifo,
            workers,
            ai_hold_workers,
            ai_cancel_workers,
            told: catalog
                .entries::<EndingBinding>(ENDINGS)?
                .iter()
                .map(|entry| entry.id.to_owned())
                .collect(),
        })
    }
    pub fn get(&self, id: &str) -> Result<RegisteredWorker> {
        self.workers.get(id).copied().ok_or(Error::Invalid)
    }
    pub fn iter(&self) -> impl Iterator<Item = RegisteredWorker> + '_ {
        self.workers.values().copied()
    }
    pub(crate) fn tenant_fifo(&self, worker: &str, args: &Value) -> Result<Option<i64>> {
        self.tenant_fifo
            .get(worker)
            .map(|policy| (policy.0)(args))
            .transpose()
    }
    pub(crate) fn told(&self) -> &[String] {
        &self.told
    }
    pub(crate) fn ai_hold_workers(&self) -> &[String] {
        &self.ai_hold_workers
    }
    pub(crate) fn ai_cancel_workers(&self) -> &[String] {
        &self.ai_cancel_workers
    }
    pub(crate) fn ai_policy(&self, id: &str) -> OnAiTenantOff {
        self.workers
            .get(id)
            .map(|w| w.definition.on_ai_tenant_off)
            .unwrap_or(OnAiTenantOff::Cancel)
    }
}
fn validate(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        let worker = entry.get::<Worker>()?;
        let bytes = entry.id.as_bytes();
        if bytes.is_empty()
            || bytes.len() > 128
            || !bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit()
            || !bytes
                .iter()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_/-".contains(b))
            || !(1..=100).contains(&worker.max_attempts)
        {
            return Err(RegistryError::Contribution(format!(
                "invalid queue worker {} at {}:{}",
                entry.id, entry.provenance.source, entry.provenance.line
            )));
        }
    }
    Ok(())
}
inventory::submit! { Consumer::new::<Worker>(WORKERS,"base/queue",validate) }
