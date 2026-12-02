//! Installation-owner policy for admitting customer code Extensions (ADR 28).
use super::{
    render, InstallationMode, Instances, SystemPages, INSTALLATION_MODE_KEY, INSTALLATION_MODE_SET,
};
use bilibi_database::Db;
use bilibi_database::{Error, MutationTransaction, Result};
use bilibi_settings::Target;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    Alert, Button, ButtonVariant, Card, Choice, Field, FlashGroup, FlashMap, Form, Header, Html,
    InputKind, Page, PageVariant, StatusKind,
};
use serde_json::{json, Value};

pub const VIEW: &str = "base.system.installation.view";
/// The line under the page title, shared with `Page::description` so page search matches it.
pub(super) const DESCRIPTION: &str =
    "Choose whether this whole server may run customer code Extensions.";
pub const CHANGE: &str = "base.system.installation.mode.change";
bilibi_step_up::declare!(
    "base/system",
    bilibi_step_up::Operation::new(VIEW, "Open installation policy").floor()
);
bilibi_step_up::declare!(
    "base/system",
    bilibi_step_up::Operation::new(CHANGE, "Change installation policy")
        .always()
        .guards_setting(INSTALLATION_MODE_KEY)
);

impl Instances {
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
        if scope.agent().is_some() {
            self.step_up.require(scope, CHANGE, &target).await?;
        } else {
            self.step_up.require_code(scope, CHANGE, &target).await?;
        }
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

pub(super) struct Editor {
    pages: SystemPages,
    mode: InstallationMode,
    pending: Option<InstallationMode>,
    flash: Option<String>,
}
impl Editor {
    pub(super) async fn new(db: &mut Db, pages: SystemPages) -> Result<Self> {
        let mode = pages.instances.installation_mode(db).await?;
        Ok(Self {
            pages,
            mode,
            pending: None,
            flash: None,
        })
    }

    pub(super) async fn body(&self, db: &Db, scope: &Scope) -> Result<String> {
        {
            let client = db.get().await?;
            bilibi_tenancy::prove_owner(&**client, scope).await?;
        }
        if self.pending.is_some() {
            return super::action_gate(
                &self.pages.instances.step_up,
                scope,
                "Installation policy",
                "/system/installation",
                "save_installation_mode",
                self.flash.as_deref(),
            )
            .await;
        }
        let customer = self.pages.instances.composition.customer_extensions();
        let field = render(
            Field::named("installation[mode]")
                .id("installation-mode")
                .kind(InputKind::Select)
                .label("Installation mode")
                .value(self.mode.as_str())
                .options(vec![
                    Choice::new("Shared service", "shared"),
                    Choice::new("Isolated installation", "isolated"),
                ]),
        )?;
        let enrolled = self.pages.instances.step_up.enrolled(scope).await?;
        let impersonating = scope.impersonator().is_some();
        let setup_href = if enrolled || impersonating {
            String::new()
        } else {
            self.pages
                .instances
                .step_up
                .prompt(scope, "/system/installation")
                .await
                .unwrap_or_default()
        };
        let mut protected =
            bilibi_ui::StepUp::new(enrolled, setup_href).impersonating(impersonating);
        protected.body = field;
        protected.reason = "to change which Extension code this installation admits.".into();
        let mut body = render(protected)?;
        body.push(&render(Alert {
            kind: StatusKind::Info,
            body: Html::text("Shared service admits only Platform or operator-reviewed Extensions. Isolated installation also admits customer code Extensions. Data settings, custom fields, labels, views and rules work the same in both modes."),
            ..Default::default()
        })?);
        if !customer.is_empty() {
            body.push(&render(Alert {
                kind: StatusKind::Warning,
                body: Html::text(&format!(
                    "Customer code is composed: {}. Build and install a code-free release before switching to Shared service.",
                    customer.join(", ")
                )),
                ..Default::default()
            })?);
        }
        let form = render(Form {
            id: "installation-policy",
            event: "save_installation_mode",
            body,
            actions: render(Button {
                id: "installation-save",
                button_type: "submit",
                variant: ButtonVariant::Primary,
                disabled: !enrolled || impersonating,
                body: Html::text("Save installation mode"),
                ..Default::default()
            })?,
            ..Default::default()
        })?;
        let mut content = render(Header {
            title: Html::text("Installation policy"),
            subtitle: DESCRIPTION,
            ..Default::default()
        })?;
        content.push(&render(FlashGroup {
            flash: FlashMap {
                error: self.flash.as_deref().unwrap_or(""),
                ..Default::default()
            },
            ..Default::default()
        })?);
        content.push(&render(Card {
            id: "installation-policy-card",
            body: form,
            ..Default::default()
        })?);
        Ok(render(Page {
            variant: PageVariant::Form,
            body: content,
            ..Default::default()
        })?
        .to_string())
    }
}
impl LiveState<Scope, Error> for Editor {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                match value.get("type").and_then(Value::as_str) {
                    Some("clear-flash") => self.flash = None,
                    Some("save_installation_mode") => {
                        let proof = value.get("proof").and_then(Value::as_str);
                        let (mode, scope) = match (self.pending, proof) {
                            (Some(mode), Some(proof)) => {
                                (mode, request.scope.clone().presenting_step_up(proof))
                            }
                            (None, None) => {
                                let mode =
                                    match value.get("installation[mode]").and_then(Value::as_str) {
                                        Some("shared") => InstallationMode::Shared,
                                        Some("isolated") => InstallationMode::Isolated,
                                        _ => return Err(Error::Invalid),
                                    };
                                (mode, request.scope.clone())
                            }
                            _ => return Err(Error::Invalid),
                        };
                        self.pending = None;
                        self.flash = None;
                        match self
                            .pages
                            .writer
                            .submit(
                                request.db,
                                &scope,
                                request.credential,
                                "save_installation_mode",
                                INSTALLATION_MODE_SET,
                                json!({
                                    "expected_mode": self.mode.as_str(),
                                    "mode": mode.as_str(),
                                }),
                            )
                            .await
                        {
                            Ok(()) => return Ok(LiveBody { redirect: Some("/system/installation".into()), flash: Some((StatusKind::Success, "Installation mode saved.".into())), ..Default::default() }),
                            Err(Error::StepUpRequired { reason: "code_required" | "invalid_code" | "locked", .. }) => {
                                self.pending = Some(mode);
                                if proof.is_some() {
                                    self.flash = Some("The 2FA code was refused.".into());
                                }
                            }
                            Err(error @ Error::StepUpRequired { reason: "not_enrolled", .. }) => {
                                return Err(error);
                            }
                            Err(Error::StepUpRequired { reason: "impersonating", .. }) => {
                                self.flash = Some("2FA is unavailable while viewing as someone else.".into());
                            }
                            Err(Error::Invalid) if mode == InstallationMode::Shared && !self.pages.instances.composition.customer_extensions().is_empty() => self.flash = Some("Shared service was refused because customer code is still composed. Build and install a code-free release first.".into()),
                            Err(Error::Forbidden) => self.flash = Some("Only the installation owner can change this setting.".into()),
                            Err(error) => return Err(error),
                        }
                    }
                    _ => return Err(Error::Invalid),
                }
            }
            Ok(LiveBody {
                html: self.body(request.db, request.scope).await?,
                ..Default::default()
            })
        })
    }
}
