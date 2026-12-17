//! The reviewed operation starts the existing importer after commit.
use crate::{
    normalize_iso, Dataset, DatasetReport, ImportError, ImportOptions, ReferenceImport, Target,
    LIST, UPDATE,
};
use bilibi_agent_api::{
    Channels, Definitions, Error as AgentError, Handler, Operation, OperationClient,
    OperationFuture, WriteHandler, DEFINITIONS,
};
use bilibi_database::{Background, Error, MutationTransaction};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_tenancy::Scope;
use bilibi_ui::page::Change;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::broadcast;
use tokio_postgres::GenericClient;

pub(crate) const COUNTRIES: &str = "core.geonames.countries.refresh";
pub(crate) const ADMIN1: &str = "core.geonames.admin1.refresh";
pub(crate) const POSTCODES: &str = "core.geonames.postcodes.refresh";
const OWNER: &str = "core/geonames";
const COUNTRY_LIMIT: usize = 26 * 26;
const ISO_FIELD: &str = "country_isos";

static REFRESH: OnceLock<Arc<Refresh>> = OnceLock::new();
pub(crate) struct Refresh {
    pub importer: Arc<ReferenceImport>,
    pub background: Arc<Background>,
}

pub(crate) fn bind(refresh: Arc<Refresh>) -> bilibi_module_registry::Result<()> {
    REFRESH.set(refresh).map_err(|_| {
        bilibi_module_registry::RegistryError::Service("duplicate GeoNames refresh binding".into())
    })
}

/// One target's result: its report, or why it was not imported.
pub(crate) struct Outcome {
    pub target: Target,
    pub result: std::result::Result<DatasetReport, ImportError>,
}

/// Where a run is: how many targets are done, of how many, and which one
/// is being imported now.
#[derive(Clone)]
pub(crate) struct Progress {
    pub done: usize,
    pub total: usize,
    pub current: Option<Target>,
}

#[derive(Default)]
pub(crate) struct Shared {
    pub total: usize,
    pub current: Option<Target>,
    pub outcomes: Vec<Outcome>,
    pub finished: bool,
}

/// The originating live page can observe this dispatch. The observer affects
/// only progress delivery and never supplies input or authority to the write.
#[derive(Clone)]
pub(crate) struct Observer {
    pub shared: Arc<Mutex<Shared>>,
    pub wake: broadcast::Sender<Change>,
}

tokio::task_local! {
    pub(crate) static OBSERVER: Observer;
}

impl Observer {
    fn change(&self, tenant: i64, update: impl FnOnce(&mut Shared)) {
        update(
            &mut self
                .shared
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        let _ = self.wake.send(Change { tenant, user: None });
    }
}

impl Refresh {
    fn start(&self, tx: &mut MutationTransaction<'_>, scope: &Scope, targets: Vec<Target>) {
        let observer = OBSERVER.try_with(Clone::clone).ok();
        let importer = self.importer.clone();
        let background = self.background.clone();
        let scope = scope.clone();
        let tenant = scope.tenant();
        tx.after_commit(move || {
            if let Some(observer) = &observer {
                observer.change(tenant, |shared| {
                    *shared = Shared {
                        total: targets.len(),
                        ..Shared::default()
                    };
                });
            }
            background.spawn("the reviewed GeoNames update", move |mut db| async move {
                let options = ImportOptions::default();
                for target in targets {
                    if let Some(observer) = &observer {
                        observer.change(tenant, |shared| shared.current = Some(target.clone()));
                    }
                    let result = importer
                        .import_as(&mut db, &scope, target.clone(), &options)
                        .await;
                    let denied = matches!(result, Err(ImportError::Access(Error::Forbidden)));
                    if let Some(observer) = &observer {
                        observer.change(tenant, |shared| {
                            shared.outcomes.push(Outcome { target, result })
                        });
                    } else if let Err(error) = result {
                        bilibi_module_registry::server_log!(
                            Warning,
                            "GeoNames refresh of {target} failed: {error}"
                        );
                    }
                    if denied {
                        break;
                    }
                }
                if let Some(observer) = &observer {
                    observer.change(tenant, |shared| shared.finished = true);
                }
            });
        });
    }
}

enum Update {
    Dataset(Dataset),
    Postcodes,
}

impl Update {
    async fn targets(
        &self,
        client: &impl GenericClient,
        scope: &Scope,
        input: &Value,
    ) -> Result<Vec<Target>, AgentError> {
        bilibi_authz::authorize_key(client, scope, LIST).await?;
        bilibi_authz::authorize_key(client, scope, UPDATE).await?;
        if let Self::Dataset(dataset) = self {
            return Ok(vec![Target::Dataset(*dataset)]);
        }
        let invalid_isos = || {
            bilibi_agent_api::invalid(
                ISO_FIELD,
                "Choose existing countries by their two-letter ISO codes",
            )
        };
        let input = input[ISO_FIELD].as_array().ok_or_else(invalid_isos)?;
        if input.is_empty() || input.len() > COUNTRY_LIMIT {
            return Err(invalid_isos());
        }
        let isos: BTreeSet<_> = input
            .iter()
            .map(|item| {
                item.as_str()
                    .and_then(normalize_iso)
                    .ok_or_else(invalid_isos)
            })
            .collect::<Result<_, _>>()?;
        let isos: Vec<_> = isos.into_iter().collect();
        let rows = client
            .query(
                "SELECT iso FROM geonames_countries WHERE iso = ANY($1) ORDER BY iso",
                &[&isos],
            )
            .await
            .map_err(Error::from)?;
        if rows.len() != isos.len() {
            return Err(invalid_isos());
        }
        Ok(isos.into_iter().map(Target::Postcodes).collect())
    }
}

impl WriteHandler for Update {
    fn owner(&self) -> &'static str {
        OWNER
    }
    fn page(&self) -> Option<bilibi_agent_api::ResultPage> {
        Some(bilibi_agent_api::ResultPage::fixed(match self {
            Self::Dataset(Dataset::Countries) => crate::COUNTRIES_PATH,
            Self::Dataset(Dataset::Admin1) => crate::ADMIN1_PATH,
            Self::Dataset(Dataset::Cities) => return None,
            Self::Postcodes => crate::POSTCODES_PATH,
        }))
    }

    fn preview<'a>(
        &'a self,
        client: &'a dyn OperationClient,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let targets = self
                .targets(client.sql_client().await?, scope, input)
                .await?;
            Ok(json!({
                "action": "Start a GeoNames update in the background",
                "targets": targets.iter().map(ToString::to_string).collect::<Vec<_>>(),
            })
            .into())
        })
    }

    fn commit<'a>(
        &'a self,
        tx: &'a mut MutationTransaction<'_>,
        scope: &'a Scope,
        input: &'a Value,
    ) -> OperationFuture<'a> {
        Box::pin(async move {
            let targets = self.targets(tx.sql(), scope, input).await?;
            let result = json!({
                "status": "started",
                "targets": targets.iter().map(ToString::to_string).collect::<Vec<_>>(),
            });
            REFRESH
                .get()
                .ok_or(Error::Internal)?
                .start(tx, scope, targets);
            Ok(result.into())
        })
    }
}

fn dataset_input() -> Value {
    json!({"type": "object", "properties": {}, "additionalProperties": false})
}

fn postcode_input() -> Value {
    json!({
        "type": "object",
        "properties": {"country_isos": {
            "type": "array",
            "items": {"type": "string", "maxLength": 2},
            "description": "Two-letter ISO codes of the countries whose postcode files to import or update.",
        }},
        "required": ["country_isos"],
        "additionalProperties": false,
    })
}

fn output() -> Value {
    json!({"type": "object", "description": "Accepted background update and its targets. The receipt does not report import completion."})
}

inventory::submit! { Contribution::new(DEFINITIONS, "geonames.refresh", Provenance { module: OWNER, source: file!(), line: line!() }, &Definitions {
    operations: &[
        Operation { key: COUNTRIES, title: "Update GeoNames countries", summary: "Start a background update of the installation's country reference data from GeoNames.", keywords: &["geonames", "countries", "refresh", "import"], capability: UPDATE, input: dataset_input, output, handler: Handler::SafeWrite(&Update::Dataset(Dataset::Countries)), channels: Channels::Every, step_up: &[] },
        Operation { key: ADMIN1, title: "Update GeoNames first-level divisions", summary: "Start a background update of first-level divisions for every country from GeoNames.", keywords: &["geonames", "admin1", "states", "provinces", "refresh", "import"], capability: UPDATE, input: dataset_input, output, handler: Handler::SafeWrite(&Update::Dataset(Dataset::Admin1)), channels: Channels::Every, step_up: &[] },
        Operation { key: POSTCODES, title: "Import or update GeoNames postcodes", summary: "Start a background update or first import of postcodes for the selected countries from GeoNames.", keywords: &["geonames", "postcodes", "refresh", "import"], capability: UPDATE, input: postcode_input, output, handler: Handler::SafeWrite(&Update::Postcodes), channels: Channels::Every, step_up: &[] },
    ],
    guides: &[],
}) }
