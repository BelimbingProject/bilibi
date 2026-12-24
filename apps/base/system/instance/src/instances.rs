//! Server role and installation mode policy facade.
use crate::{
    core_administrator, InstallationMode, Instance, Role, INSTALLATION_MODE_KEY, INSTANCE_MANAGE,
    INSTANCE_ROLE_KEY,
};
use bilibi_database::{Db, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_settings::{Settings, Target};
use bilibi_step_up::StepUp;
use bilibi_tenancy::Scope;
use serde_json::json;
use std::sync::Arc;

pub const CHANGE_ROLE: &str = "base.system.instance.role.change";
pub const CHANGE_INSTALLATION: &str = "base.system.installation.mode.change";

/// Core Administrator instance settings and installation mode policy.
pub struct Instances {
    settings: Arc<Settings>,
    boundary: Arc<MutationBoundary>,
    step_up: Arc<StepUp>,
    composition: Arc<bilibi_module_registry::Composition>,
}

/// One complete settings submission. The expected role fences a stale caller.
#[derive(Clone)]
pub struct InstanceSettings {
    pub expected_role: Role,
    pub role: Role,
}

impl Instances {
    pub fn new(
        settings: Arc<Settings>,
        boundary: Arc<MutationBoundary>,
        step_up: Arc<StepUp>,
        composition: Arc<bilibi_module_registry::Composition>,
    ) -> Self {
        Self {
            settings,
            boundary,
            step_up,
            composition,
        }
    }

    pub async fn authorize_in(
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<()> {
        bilibi_authz::authorize_operator(client, scope, INSTANCE_MANAGE).await?;
        if core_administrator(client, scope).await? {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }

    pub async fn resolve(&self, db: &Db) -> Result<Instance> {
        let client = db.get().await?;
        Instance::resolve(&self.settings, &**client).await
    }

    pub async fn read_stored(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
    ) -> Result<Instance> {
        Instance::resolve(&self.settings, client).await
    }

    pub async fn save(&self, db: &mut Db, scope: &Scope, input: InstanceSettings) -> Result<()> {
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(&mut *client, scope.mutation_context("system.instance.save"))
            .await?;
        self.save_in(&mut tx, scope, input).await?;
        tx.commit().await
    }

    pub async fn save_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        input: InstanceSettings,
    ) -> Result<()> {
        Self::authorize_in(tx.sql(), scope).await?;
        // Serialize role changes and compare the expected role before spending a code.
        tx.sql()
            .execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
                &[&"base/system.instance"],
            )
            .await?;
        let before = Instance::resolve(&self.settings, tx.sql()).await?;
        if before.role != input.expected_role {
            return Err(Error::Invalid);
        }
        if input.role != before.role {
            let target = format!(
                "instance.role:{}:{}",
                before.role.env_value(),
                input.role.env_value()
            );
            self.step_up.require(scope, CHANGE_ROLE, &target).await?;
            self.settings
                .put(
                    tx,
                    scope,
                    Target::Global,
                    INSTANCE_ROLE_KEY,
                    json!(input.role.env_value()),
                )
                .await?;
        }
        Ok(())
    }

    pub async fn installation_mode(&self, db: &mut Db) -> Result<InstallationMode> {
        let client = db.get_mut().await?;
        let tx = client.transaction().await?;
        self.installation_mode_in(&*tx).await
    }

    pub async fn installation_mode_in(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
    ) -> Result<InstallationMode> {
        client
            .execute(
                "SELECT pg_advisory_xact_lock_shared(hashtextextended($1,0))",
                &[&"base/system.installation-mode"],
            )
            .await?;
        InstallationMode::resolve(&self.settings, client).await
    }

    pub async fn installation_mode_for_update_in(
        &self,
        client: &(impl tokio_postgres::GenericClient + Sync),
    ) -> Result<InstallationMode> {
        client
            .execute(
                "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
                &[&"base/system.installation-mode"],
            )
            .await?;
        InstallationMode::resolve(&self.settings, client).await
    }

    pub fn customer_extensions(&self) -> Vec<&'static str> {
        self.composition.customer_extensions()
    }

    pub fn validate_installation_mode(&self, mode: InstallationMode) -> Result<()> {
        self.composition
            .validate_installation_mode(mode.as_str())
            .map_err(|_| Error::Invalid)
    }

    /// Startup and installer policy: shared services never load customer code.
    pub async fn validate_composition(&self, db: &mut Db) -> Result<()> {
        let mode = self.installation_mode(db).await?;
        self.composition.validate_installation_mode(mode.as_str())?;
        Ok(())
    }

    pub async fn change_installation_mode(
        &self,
        db: &mut Db,
        scope: &Scope,
        expected: InstallationMode,
        mode: InstallationMode,
    ) -> Result<()> {
        let client = db.get_mut().await?;
        let mut tx = self
            .boundary
            .begin(
                &mut *client,
                scope.mutation_context("system.installation-mode.change"),
            )
            .await?;
        self.change_installation_mode_in(&mut tx, scope, expected, mode)
            .await?;
        tx.commit().await
    }

    pub async fn change_installation_mode_in(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        expected: InstallationMode,
        mode: InstallationMode,
    ) -> Result<()> {
        bilibi_tenancy::prove_owner(tx.sql(), scope).await?;
        let before = self.installation_mode_for_update_in(tx.sql()).await?;
        if before != expected {
            return Err(Error::Invalid);
        }
        if mode == before {
            return Ok(());
        }
        if self
            .composition
            .validate_installation_mode(mode.as_str())
            .is_err()
        {
            return Err(Error::Invalid);
        }
        let target = format!("installation.mode:{}:{}", before.as_str(), mode.as_str());
        self.step_up
            .require(scope, CHANGE_INSTALLATION, &target)
            .await?;
        self.settings
            .put(
                tx,
                scope,
                Target::Global,
                INSTALLATION_MODE_KEY,
                json!(mode.as_str()),
            )
            .await?;
        Ok(())
    }
}
