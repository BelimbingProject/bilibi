//! `/settings/profile`: the signed-in account's own
//! name, email and landing page. The account is the session's and nothing
//! else: no id is taken from the request, no capability applies, and the
//! landing choice is validated against the menu this account can open.
use super::*;
use crate::{
    accounts::{profile_fields, FieldError},
    preference_operations::{LANDING_READ, LANDING_RESTORE, LANDING_SET},
    profile_agent::{READ, REMOVE_IMAGE, UPDATE},
    CredentialError, LandingPage,
};
use bilibi_agent_api::{page::Call, Error as OperationError};
use bilibi_database::Db;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    ActionLink, Alert, Button, ButtonVariant, Card, Choice, Field, FlashGroup, Form, Header,
    IdentityImage, InputKind, StatusKind, UploadSpec, Uploads,
};
use serde_json::json;

pub(crate) const SERVICE: &str = "core/user.profile";

inventory::submit! { bilibi_module_registry::Contribution::new(
    bilibi_module_registry::contributions::PAGE_WRITES, SERVICE,
    bilibi_module_registry::Provenance { module: "core/user", source: file!(), line: line!() },
    &bilibi_module_registry::contributions::PageWrites {
        service: SERVICE,
        contracts: &[("save_profile", UPDATE), ("remove_profile_image", REMOVE_IMAGE), ("save_profile", LANDING_SET), ("save_profile", LANDING_RESTORE)],
        pending: bilibi_module_registry::contributions::Pending::Multiple(&[
            bilibi_module_registry::contributions::Pending::HumanOnly {
                events: &["save_profile_image"],
                reason: "Uploading a profile picture requires the image bytes and Media upload proof from the browser.",
            },
            bilibi_module_registry::contributions::Pending::HumanOnly {
                events: &["send_verification"],
                reason: "Sending a sign-in email confirmation requires the account holder's portable browser session.",
            },
        ]),
    },
) }

const PROFILE_IMAGE_UPLOAD: &str = "profile_image";
const PROFILE_IMAGE_TYPES: [&str; 7] = [
    ".png",
    ".jpg",
    ".jpeg",
    ".webp",
    "image/png",
    "image/jpeg",
    "image/webp",
];

#[derive(Template)]
#[template(path = "profile.html")]
struct View {
    flash: Html,
    header: Html,
    current: bilibi_ui::SettingsTab,
    show_ownership: bool,
    heading: &'static str,
    subheading: &'static str,
    desk_notice: Html,
    image_card: Html,
    profile_card: Html,
}

pub(crate) struct Profile {
    pages: Pages,
    name: String,
    email: String,
    saved_email: String,
    can_change_email: bool,
    confirmation_address: Option<String>,
    profile_version: String,
    landing: String,
    saved_landing: String,
    landing_version: String,
    errors: Vec<FieldError>,
    flash: Flash,
    loaded: bool,
    uploads: Uploads,
}
impl Profile {
    pub fn new(pages: Pages) -> Self {
        Self {
            pages,
            name: String::new(),
            email: String::new(),
            saved_email: String::new(),
            can_change_email: false,
            confirmation_address: None,
            profile_version: String::new(),
            landing: String::new(),
            saved_landing: String::new(),
            landing_version: String::new(),
            errors: Vec::new(),
            flash: Flash::default(),
            loaded: false,
            uploads: Uploads::new([UploadSpec::new(
                PROFILE_IMAGE_UPLOAD,
                crate::PROFILE_IMAGE_MAX_BYTES,
            )
            .accept(PROFILE_IMAGE_TYPES)]),
        }
    }
    /// Re-read from the domain, never the session seed: a save must show the
    /// values it stored.
    async fn load(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        let profile = self.read(db, scope, READ).await?;
        self.name = profile["name"].as_str().ok_or(Error::Internal)?.to_owned();
        self.email = profile["email"].as_str().ok_or(Error::Internal)?.to_owned();
        self.saved_email.clone_from(&self.email);
        self.can_change_email = profile["can_change_email"] == true;
        self.confirmation_address = profile["can_confirm"]
            .as_bool()
            .ok_or(Error::Internal)?
            .then(|| self.email.clone());
        self.profile_version = profile["version"]
            .as_str()
            .ok_or(Error::Internal)?
            .to_owned();
        let landing = self.read(db, scope, LANDING_READ).await?;
        self.saved_landing = landing["menu_id"]
            .as_str()
            .ok_or(Error::Internal)?
            .to_owned();
        self.landing.clone_from(&self.saved_landing);
        self.landing_version = landing["version"]
            .as_str()
            .ok_or(Error::Internal)?
            .to_owned();
        self.loaded = true;
        Ok(())
    }
    async fn read(&self, db: &mut Db, scope: &Scope, contract: &str) -> Result<Value> {
        let reply = self
            .pages
            .contracts
            .read(db, scope, contract, &json!({}))
            .await
            .map_err(|error| match error {
                OperationError::Backend(error) => error,
                OperationError::Forbidden => Error::Forbidden,
                _ => Error::Internal,
            })?;
        Ok(reply["result"].clone())
    }

    fn changing_email(&self) -> bool {
        crate::accounts::validate_email(&self.email).is_ok_and(|email| email != self.saved_email)
    }

    fn errors_for(&self, field: &str) -> Vec<String> {
        let label = match field {
            "name" => "Name",
            "email" => "Email",
            "current_password" => "Current password",
            "person_id" => "Person",
            "affiliation_id" => "Company",
            "landing_menu_id" => "Page after sign-in",
            _ => "",
        };
        self.errors
            .iter()
            .filter(|e| e.field == field)
            .map(|e| match (field, e.message.as_str()) {
                ("name", "can't be blank") => "Enter your name.".into(),
                ("name", "should be at most 255 character(s)") => {
                    "Name must be 255 characters or fewer.".into()
                }
                ("current_password", "can't be blank") => "Enter your current password.".into(),
                ("email", "can't be blank") => "Enter your email address.".into(),
                ("email", "must be an email address") => "Enter a valid email address.".into(),
                ("email", "has already been taken") => {
                    "This email address is already in use.".into()
                }
                _ => bilibi_ui::error_sentence(label, &e.message),
            })
            .collect()
    }
    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        if !self.loaded {
            self.load(db, scope).await?;
        }
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "users").await?;
        let pages: Vec<LandingPage> = self.pages.users.landing_pages(&**client, scope).await?;
        let image_url = self.pages.users.profile_image_url(&**client, scope).await;
        let show_ownership = bilibi_tenancy::ownership_visible(&**client, scope).await?;
        let desk_href = if scope.actor().kind() == bilibi_tenancy::AccountKind::Staff
            && scope.current_company().is_none()
            && bilibi_authz::holds_proof(&**client, scope, crate::contributions::DESK_MANAGE)
                .await?
        {
            if bilibi_authz::holds_proof(&**client, scope, crate::contributions::VIEW).await? {
                Some(format!("/users/{}", scope.user()))
            } else if bilibi_authz::holds_proof(&**client, scope, crate::contributions::LIST)
                .await?
            {
                Some("/users".to_owned())
            } else {
                None
            }
        } else {
            None
        };
        db.release();
        let name = render(
            &Field::in_form("profile", "name")
                .id("profile-name")
                .label(words.get(&crate::record_fields::get("name")))
                .value(&self.name)
                .autocomplete("name")
                .errors(self.errors_for("name"))
                .attr("data-debounce", "300"),
        )?;
        let email = Field::in_form("profile", "email")
            .id("profile-email")
            .kind(InputKind::Email)
            .label(words.get(&crate::record_fields::get("email")))
            .value(&self.email)
            .autocomplete("email")
            .errors(self.errors_for("email"))
            .attr("data-debounce", "300");
        let mut email = render(&if self.can_change_email {
            email
        } else {
            email.readonly()
        })?;
        if self.can_change_email && self.changing_email() {
            email.push(&render(
                &bilibi_ui::SecretInput::in_form("profile", "current_password", "password")
                    .id("profile-current-password")
                    .label("Current password")
                    .errors(self.errors_for("current_password"))
                    .attrs(bilibi_ui::Attrs {
                        autocomplete: Some("current-password".into()),
                        ..Default::default()
                    }),
            )?);
        }
        let landing = render(
            &Field::in_form("profile", "landing_menu_id")
                .id("profile-landing")
                .kind(InputKind::Select)
                .label("Page after sign-in")
                .prompt("Default (first page you can open)")
                .value(&self.landing)
                .options(
                    pages
                        .iter()
                        .map(|page| Choice::new(page.label, page.id))
                        .collect(),
                )
                .errors(self.errors_for("landing_menu_id")),
        )?;
        let initials = self
            .name
            .split_whitespace()
            .take(2)
            .filter_map(|part| part.chars().next())
            .collect::<String>()
            .to_uppercase();
        let image_body = render(&ProfileImageFields {
            preview: render(&IdentityImage::person(image_url.as_deref(), &initials).preview())?,
            input: render(
                &self
                    .uploads
                    .input(PROFILE_IMAGE_UPLOAD, "profile-image-input")
                    .label("Upload")
                    .immediate(),
            )?,
        })?;
        let mut image_actions = Vec::new();
        if image_url.is_some() {
            image_actions.push(render(&Button {
                id: "profile-image-remove",
                button_type: "button",
                event: "remove_profile_image",
                working: "Removing…",
                body: Html::text("Remove"),
                ..Button::default()
            })?);
        }
        let image_form = render(&Form {
            id: "profile-image-form",
            event: "save_profile_image",
            body: image_body,
            actions: image_actions.into_iter().collect(),
            ..Form::default()
        })?;
        let save = render(&Button {
            id: "profile-save",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Saving…",
            body: Html::text("Save"),
            ..Button::default()
        })?;
        let profile_version = render(
            &Field::in_form("profile", "version")
                .id("profile-version")
                .kind(InputKind::Hidden)
                .value(&self.profile_version),
        )?;
        let landing_version = render(
            &Field::in_form("profile", "landing_version")
                .id("profile-landing-version")
                .kind(InputKind::Hidden)
                .value(&self.landing_version),
        )?;
        let profile_body: Html = [name, email, landing, profile_version, landing_version]
            .into_iter()
            .collect();
        let profile_form = Form {
            id: "profile-form",
            event: "validate",
            change: true,
            body: profile_body,
            actions: save,
            ..Form::default()
        }
        .submit_event("save_profile")
        .map_err(|_| Error::Internal)?;
        let mut profile_card_body = if self.confirmation_address.as_ref() != Some(&self.email) {
            Html::EMPTY
        } else {
            let send = render(&Button {
                id: "profile-send-verification",
                button_type: "button",
                event: "send_verification",
                working: "Sending…",
                body: Html::text("Send confirmation link"),
                ..Button::default()
            })?;
            render(&Alert {
                id: "profile-unverified",
                kind: StatusKind::Info,
                class: "ui-after",
                body: render(&bilibi_ui::Cluster {
                    parts: vec![Html::text("Email not confirmed"), send],
                })?,
            })?
        };
        profile_card_body.push(&profile_form);
        let desk_notice = if scope.actor().kind() == bilibi_tenancy::AccountKind::Staff
            && scope.current_company().is_none()
        {
            let body = if let Some(href) = desk_href.as_deref() {
                let mut html = Html::text("Your account has no desk yet. ");
                html.push(&render(&ActionLink {
                    id: "profile-no-desk-users",
                    href,
                    body: Html::text("Add a desk"),
                    ..ActionLink::default()
                })?);
                html.push(&Html::text(" to work in a company."));
                html
            } else {
                Html::text("Your account has no desk yet. Ask your administrator for a desk.")
            };
            render(&Alert {
                id: "profile-no-desk-notice",
                kind: StatusKind::Error,
                class: "",
                body,
            })?
        } else {
            Html::EMPTY
        };
        let view = View {
            flash: render(&FlashGroup {
                id: "flash-group",
                flash: self.flash.map(),
            })?,
            header: render(&Header {
                title: Html::text("My settings"),
                subtitle: "",
                ..Header::default()
            })?,
            current: bilibi_ui::SettingsTab::Profile,
            show_ownership,
            heading: "Profile",
            subheading: "",
            desk_notice,
            image_card: render(&Card {
                id: crate::contributions::PROFILE_PICTURE.anchor,
                title: crate::contributions::PROFILE_PICTURE.title,
                in_section: true,
                body: image_form,
                ..Card::default()
            })?,
            profile_card: render(&Card {
                id: crate::contributions::PROFILE_DETAILS.anchor,
                title: crate::contributions::PROFILE_DETAILS.title,
                in_section: true,
                body: profile_card_body,
                ..Card::default()
            })?,
        };
        Ok(LiveBody {
            html: view.render().map_err(|_| Error::Internal)?,
            rows: 1,
            ..LiveBody::default()
        })
    }
    fn validate(&self) -> Vec<FieldError> {
        profile_fields(&self.name, &self.email)
            .err()
            .unwrap_or_default()
    }
    async fn save(
        &mut self,
        request: &mut LiveRequest<'_, Scope>,
        profile_version: &str,
        landing_version: &str,
        current_password: String,
    ) -> Result<()> {
        let call = Call {
            scope: request.scope,
            credential: request.credential,
            service: SERVICE,
            event: "save_profile",
            contract: UPDATE,
        };
        let submit = self.pages.contracts.submit(
            request.db,
            &call,
            json!({"version":profile_version,"name":self.name,"email":self.email}),
        );
        let outcome = crate::profile_agent::CURRENT_PASSWORD
            .scope(current_password, submit)
            .await;
        match outcome {
            Ok(saved) => {
                let email_changed = saved["result"]["email_changed"].as_bool().unwrap_or(false);
                let landing = if self.landing == self.saved_landing {
                    Ok(())
                } else {
                    let mut input = json!({"version":landing_version});
                    let contract = if self.landing.is_empty() {
                        LANDING_RESTORE
                    } else {
                        input["menu_id"] = json!(self.landing);
                        LANDING_SET
                    };
                    self.pages
                        .contracts
                        .submit(
                            request.db,
                            &Call {
                                scope: request.scope,
                                credential: request.credential,
                                service: SERVICE,
                                event: "save_profile",
                                contract,
                            },
                            input,
                        )
                        .await
                        .map(|_| ())
                };
                self.load(request.db, request.scope).await?;
                match landing {
                    Ok(()) if email_changed && !self.pages.users.verification_configured() => {
                        self.flash.error("Your email was saved. Ask your administrator to set up email confirmation.");
                    }
                    Ok(()) => {
                        self.flash.success(if saved["result"]["confirmation_queued"] == true {
                            "Check your inbox to confirm your new email address."
                        } else if email_changed {
                            "Request a confirmation link for your new address in a minute."
                        } else {
                            "Profile saved."
                        })
                    }
                    Err(OperationError::InvalidInput(fields)) => {
                        self.errors = fields.into_values().flatten().map(|message| FieldError {
                            field: "landing_menu_id",
                            message,
                        }).collect();
                        self.flash.error("Your name and email were saved. Choose a valid page after sign-in.");
                    }
                    Err(OperationError::Backend(Error::Unauthorized)) => {
                        return Err(Error::Unauthorized)
                    }
                    Err(_) => self
                        .flash
                        .error("Your name and email were saved, but your page after sign-in was not. Reload and try again."),
                }
            }
            Err(OperationError::InvalidInput(fields)) => {
                self.errors = fields
                    .into_iter()
                    .flat_map(|(field, messages)| {
                        let field = match field.as_str() {
                            "name" => "name",
                            "email" => "email",
                            "current_password" => "current_password",
                            _ => "profile",
                        };
                        messages
                            .into_iter()
                            .map(move |message| FieldError { field, message })
                    })
                    .collect()
            }
            Err(OperationError::Backend(Error::Unauthorized)) => return Err(Error::Unauthorized),
            Err(OperationError::Forbidden | OperationError::Backend(Error::Forbidden)) => self
                .flash
                .error("Your profile was not saved. Check your access or try again."),
            Err(_) => {
                self.flash
                    .error("Your profile was not saved. Check your access or try again.");
                self.load(request.db, request.scope).await?;
            }
        }
        Ok(())
    }

    async fn save_image(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        let Some(file) = self
            .uploads
            .consume(PROFILE_IMAGE_UPLOAD)
            .into_iter()
            .next()
        else {
            self.flash.error("Choose a PNG, JPEG or WebP image first.");
            return Ok(());
        };
        match self
            .pages
            .users
            .save_profile_image(db,
                scope,
                bilibi_media::Upload {
                    filename: file.name,
                    bytes: file.bytes,
                },
            )
            .await
        {
            Ok(()) => self.flash.success("Profile picture uploaded."),
            Err(bilibi_media::Error::DisallowedType | bilibi_media::Error::InvalidUpload) => self
                .flash
                .error("That file is not a PNG, JPEG or WebP image."),
            Err(bilibi_media::Error::InvalidSize) => {
                self.flash.error("That image is empty or too large.")
            }
            Err(bilibi_media::Error::StorageNotConfigured) => self.flash.error(
                "Your profile picture was not saved. Ask your administrator to configure the private attachment disk under Media storage disks in Administration → System → Settings.",
            ),
            Err(bilibi_media::Error::UnsafeStorageRoot) => self.flash.error(
                "Your profile picture was not saved. Ask your administrator to check the private folder and its permissions under Media storage disks in Administration → System → Settings.",
            ),
            Err(bilibi_media::Error::Database(Error::Unauthorized)) => {
                return Err(Error::Unauthorized)
            }
            Err(_) => self.flash.error("The profile picture could not be stored."),
        }
        Ok(())
    }

    async fn send_verification(&mut self, request: &mut LiveRequest<'_, Scope>) -> Result<()> {
        let message = match self
            .pages
            .users
            .send_email_verification(request.db, request.credential, &request.scope.csrf)
            .await
        {
            Ok(()) => {
                self.flash
                    .success("Check your inbox for the confirmation link.");
                return Ok(());
            }
            Err(CredentialError::Other(Error::Unauthorized)) => return Err(Error::Unauthorized),
            Err(CredentialError::Other(Error::Refused(message))) => message,
            Err(CredentialError::AlreadyVerified) => {
                "This email address is already confirmed.".into()
            }
            Err(CredentialError::VerificationUnavailable) => {
                "Ask your administrator to set up email confirmation.".into()
            }
            Err(CredentialError::Other(Error::Forbidden)) => {
                "The confirmation link could not be sent. Reload the page and try again.".into()
            }
            Err(CredentialError::Delivery) => {
                self.flash
                    .error("The confirmation link could not be sent. Try again in a minute.");
                return Ok(());
            }
            Err(_) => {
                self.flash.error("The confirmation link could not be sent.");
                return Ok(());
            }
        };
        let profile = self.read(request.db, request.scope, READ).await?;
        if profile["can_confirm"] == false {
            self.confirmation_address = None;
        }
        self.flash.error(&message);
        Ok(())
    }

    async fn remove_image(&mut self, request: &mut LiveRequest<'_, Scope>) -> Result<()> {
        match self
            .pages
            .contracts
            .submit(
                request.db,
                &Call {
                    scope: request.scope,
                    credential: request.credential,
                    service: SERVICE,
                    event: "remove_profile_image",
                    contract: REMOVE_IMAGE,
                },
                json!({}),
            )
            .await
        {
            Ok(_) => {
                self.uploads.clear(PROFILE_IMAGE_UPLOAD);
                self.flash.success("Profile picture removed.");
            }
            Err(OperationError::Backend(Error::Unauthorized)) => {
                return Err(Error::Unauthorized);
            }
            Err(_) => self
                .flash
                .error("The profile picture could not be removed."),
        }
        Ok(())
    }
}
impl LiveState<Scope, Error> for Profile {
    fn update<'a>(&'a mut self, mut request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                match event(value)? {
                    "clear-flash" => self.flash.dismiss(value.get("key").and_then(Value::as_str)),
                    "save_profile_image" => self.save_image(request.db, request.scope).await?,
                    "remove_profile_image" => self.remove_image(&mut request).await?,
                    "send_verification" => self.send_verification(&mut request).await?,
                    action @ ("validate" | "save_profile") => {
                        if !self.loaded {
                            self.load(request.db, request.scope).await?;
                        }
                        let mut fields = bilibi_ui::params::form_values_checked(
                            value,
                            "profile",
                            bilibi_ui::params::FIELD_LIMIT,
                        )
                        .map_err(bilibi_database::Error::refused)?;
                        let current_password =
                            fields.remove("current_password").unwrap_or_default();
                        let profile_version = fields.get("version").ok_or(Error::Invalid)?;
                        let landing_version =
                            fields.get("landing_version").ok_or(Error::Invalid)?;
                        if profile_version != &self.profile_version
                            || landing_version != &self.landing_version
                        {
                            self.load(request.db, request.scope).await?;
                            self.errors.clear();
                            self.flash.error(bilibi_ui::stale_record());
                            return self.view(request.db, request.scope).await;
                        }
                        self.name = fields.get("name").cloned().unwrap_or_default();
                        self.email = fields.get("email").cloned().unwrap_or_default();
                        self.landing = fields.get("landing_menu_id").cloned().unwrap_or_default();
                        self.errors = self.validate();
                        self.flash.clear();
                        if action == "save_profile" && self.errors.is_empty() {
                            self.save(
                                &mut request,
                                profile_version,
                                landing_version,
                                current_password,
                            )
                            .await?;
                        }
                    }
                    _ => return Err(Error::Invalid),
                }
            }
            self.view(request.db, request.scope).await
        })
    }
    fn uploads(&mut self) -> Option<&mut Uploads> {
        Some(&mut self.uploads)
    }
}

#[derive(Template)]
#[template(
    source = r#"<div class="flex items-center gap-3"><span class="shrink-0">{{ preview }}</span><div>{{ input }}</div></div>"#,
    ext = "html"
)]
struct ProfileImageFields {
    preview: Html,
    input: Html,
}
