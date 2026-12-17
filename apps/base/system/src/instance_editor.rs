//! Core Administrator settings for the stored server role.
use super::{
    render, Instance, Role, SystemPages, INSTANCE_MANAGE, INSTANCE_ROLE_KEY, INSTANCE_SAVE,
};
use bilibi_database::{Db, Error, MutationBoundary, MutationTransaction, Result};
use bilibi_settings::{Settings, Target};
use bilibi_step_up::StepUp;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    Button, ButtonVariant, Card, Choice, Field, FlashGroup, FlashMap, Form, Header, Html,
    InputKind, Page, PageVariant, StatusKind,
};
use serde_json::{json, Value};
use std::sync::Arc;

pub const SERVICE: &str = "base/system.instances";
/// The line under the page title, shared with `Page::description` so page search matches it.
pub(super) const DESCRIPTION: &str = "Set the stored role as Dev, Staging, or Production";
pub const CHANGE_ROLE: &str = "base.system.instance.role.change";
bilibi_step_up::declare!(
    "base/system",
    bilibi_step_up::Operation::new(CHANGE_ROLE, "Change the server role")
        .always()
        .guards_setting(INSTANCE_ROLE_KEY)
);

/// Core Administrator settings and the current 2FA enforcement policy.
pub struct Instances {
    pub(super) settings: Arc<Settings>,
    pub(super) boundary: Arc<MutationBoundary>,
    pub(super) step_up: Arc<StepUp>,
    pub(super) composition: Arc<bilibi_module_registry::Composition>,
}
/// One complete settings submission. The expected role fences a stale page.
#[derive(Clone)]
pub struct InstanceSettings {
    pub expected_role: Role,
    pub role: Role,
}
impl Instances {
    pub async fn core_administrator(
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<bool> {
        Ok(scope.impersonator().is_none()
            && bilibi_authz::roles::assigned(client, scope, scope.user())
                .await?
                .iter()
                .any(|role| role.is_system && role.code.as_deref() == Some("core_admin")))
    }
    pub async fn authorize_in(
        client: &(impl tokio_postgres::GenericClient + Sync),
        scope: &Scope,
    ) -> Result<()> {
        bilibi_authz::authorize_operator(client, scope, INSTANCE_MANAGE).await?;
        if Self::core_administrator(client, scope).await? {
            Ok(())
        } else {
            Err(Error::Forbidden)
        }
    }
    /// Whether the signed-in account is the Core Administrator, as an unlogged
    /// read for the shell to choose a link. The caller adds the capability
    /// from its own effective set; the editor and `save` still run `authorize_in`.
    pub async fn is_core_administrator(&self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        Self::core_administrator(&**client, scope).await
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
        // Serialize role changes and compare the page's role before spending a code.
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
}
pub(super) struct EnforcementPolicy {
    pub settings: Arc<Settings>,
}
impl bilibi_step_up::Enforcement for EnforcementPolicy {
    fn enforced<'a>(
        &'a self,
        client: &'a tokio_postgres::Client,
    ) -> bilibi_tenancy::ProofFuture<'a, bool> {
        Box::pin(
            async move { Ok(Instance::resolve(&self.settings, client).await?.role != Role::Dev) },
        )
    }
}

pub(super) struct Editor {
    pages: SystemPages,
    role: Role,
    flash: Option<String>,
    draft: Option<Value>,
    step_up_error: String,
}
impl Editor {
    pub(super) async fn new(db: &Db, pages: SystemPages) -> Result<Self> {
        let role = pages.instances.resolve(db).await?.role;
        Ok(Self {
            pages,
            role,
            flash: None,
            draft: None,
            step_up_error: String::new(),
        })
    }
    pub(super) async fn body(&self, db: &Db, scope: &Scope) -> Result<String> {
        {
            let client = db.get().await?;
            Instances::authorize_in(&**client, scope).await?;
        }
        let instance = self.pages.instances.resolve(db).await?;
        let draft = |key: &str| {
            self.draft
                .as_ref()
                .and_then(|value| value.get(format!("instance[{key}]")))
                .and_then(Value::as_str)
        };
        let role_field = render(
            Field::named("instance[role]")
                .id("instance-role")
                .kind(InputKind::Select)
                .label("Server role")
                .value(draft("role").unwrap_or(instance.role.env_value()))
                .options(vec![
                    Choice::new("Dev", "development"),
                    Choice::new("Staging", "staging"),
                    Choice::new("Production", "production"),
                ]),
        )?;
        let mut body = role_field;
        let code = super::inline_html(
            &self.pages.instances.step_up,
            scope,
            "instance-step-up",
            &[CHANGE_ROLE],
            "/system/instance",
            &self.step_up_error,
        )
        .await?;
        if !code.is_empty() {
            body.push(&code);
        }
        let form = Form {
            id: "instance-settings",
            event: "save_instance",
            body,
            actions: render(Button {
                id: "instance-save",
                button_type: "submit",
                variant: ButtonVariant::Primary,
                body: Html::text("Save"),
                ..Default::default()
            })?,
            ..Default::default()
        }
        .posting(scope.csrf.as_str())
        .map_err(|_| Error::Internal)?;
        let mut content = render(Header {
            title: Html::text("Server Instance"),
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
            id: "instance-settings-card",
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
    fn settings(&self, value: &Value) -> Result<InstanceSettings> {
        let text = |name: &str| {
            value
                .get(format!("instance[{name}]"))
                .and_then(Value::as_str)
                .unwrap_or("")
        };
        let role = match text("role") {
            "development" => Role::Dev,
            "staging" => Role::Staging,
            "production" => Role::Production,
            "" => self.role, // The shared enrollment guard disables the role field.
            _ => return Err(Error::Invalid),
        };
        Ok(InstanceSettings {
            expected_role: self.role,
            role,
        })
    }
}
impl LiveState<Scope, Error> for Editor {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let client = request.db.get().await?;
            Instances::authorize_in(&**client, request.scope).await?;
            request.db.release();
            if let LiveInput::Event(value) = request.input {
                match value.get("type").and_then(Value::as_str) {
                    Some("clear-flash") => self.flash = None,
                    Some("save_instance") => {
                        let post = bilibi_ui::StepUpCode::posted(value);
                        self.draft = Some(Value::Object(
                            ["role"]
                                .into_iter()
                                .filter_map(|key| {
                                    let key = format!("instance[{key}]");
                                    value.get(&key).cloned().map(|value| (key, value))
                                })
                                .collect(),
                        ));
                        let input = self.settings(value);
                        let scope =
                            bilibi_step_up::present_inline(request.scope, post.code, post.method);
                        self.flash = None;
                        let result = match input {
                            Ok(input) => {
                                self.pages
                                    .writer
                                    .submit(
                                        request.db,
                                        &scope,
                                        request.credential,
                                        "save_instance",
                                        INSTANCE_SAVE,
                                        json!({
                                            "expected_role": input.expected_role.env_value(),
                                            "role": input.role.env_value(),
                                        }),
                                    )
                                    .await
                            }
                            Err(error) => Err(error),
                        };
                        match result {
                            Ok(()) => return Ok(LiveBody { redirect: Some("/system/instance".into()), flash: Some((StatusKind::Success, "Instance settings saved.".into())), ..Default::default() }),
                            Err(Error::StepUpRequired { reason, .. }) => {
                                self.step_up_error = bilibi_step_up::inline_refusal(reason, post.field_posted).to_owned();
                            }
                            Err(Error::Unauthorized) => return Err(Error::Unauthorized),
                            Err(Error::Forbidden) => self.flash = Some("Only a Core Administrator can change instance settings.".into()),
                            Err(Error::Invalid) => self.flash = Some("The settings were refused. Check the values, then reload if the server role has changed.".into()),
                            Err(_) => self.flash = Some("The instance settings could not be saved. Try again.".into()),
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
