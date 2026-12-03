//! Page contract seam, bound by Authz Agent above Agent API.
use bilibi_database::{Db, Error};
use bilibi_tenancy::Scope;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    sync::{Arc, OnceLock},
};

pub enum PageWriteError {
    Backend(Error),
    Fields(BTreeMap<String, Vec<String>>),
}
pub type PageWrite<'a> = Pin<Box<dyn Future<Output = Result<Value, PageWriteError>> + Send + 'a>>;
pub trait PageWriter: Send + Sync {
    fn submit<'a>(
        &'a self,
        db: &'a mut Db,
        scope: &'a Scope,
        credential: &'a str,
        event: &'a str,
        contract: &'static str,
        input: Value,
    ) -> PageWrite<'a>;
}
#[derive(Default)]
pub struct PageWriterBinding(OnceLock<Arc<dyn PageWriter>>);
impl PageWriterBinding {
    pub fn bind(&self, writer: Arc<dyn PageWriter>) -> bilibi_module_registry::Result<()> {
        self.0.set(writer).map_err(|_| {
            bilibi_module_registry::RegistryError::Service("duplicate authz page writer".into())
        })
    }
    pub fn get(&self) -> Result<&dyn PageWriter, Error> {
        self.0.get().map(Arc::as_ref).ok_or(Error::Internal)
    }
}
