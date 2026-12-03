//! `/settings/profile`: the signed-in account's own
//! name, email and landing page. The account is the session's and nothing
//! else: no id is taken from the request, no capability applies, and the
//! landing choice is validated against the menu this account can open.
use super::*;
use crate::{
    accounts::FieldError,
    preference_operations::{LANDING_READ, LANDING_RESTORE, LANDING_SET},
    LandingPage,
};
use bilibi_agent_api::{page::Call, Error as OperationError};
use bilibi_database::Db;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    Button, ButtonVariant, Card, Choice, Field, FlashGroup, Form, Header, IdentityImage, InputKind,
    UploadSpec, Uploads,
};
use serde_json::json;

pub(crate) const SERVICE: &str = "core/user.profile";

inventory::submit! { bilibi_module_registry::Contribution::new(
    bilibi_module_registry::contributions::PAGE_WRITES, SERVICE,
    bilibi_module_registry::Provenance { module: "core/user", source: file!(), line: line!() },
    &bilibi_module_registry::contributions::PageWrites {
        service: SERVICE,
        contracts: &[("save_profile", crate::profile_agent::UPDATE), ("save_profile", LANDING_SET), ("save_profile", LANDING_RESTORE)],
        pending: bilibi_module_registry::contributions::Pending::HumanOnly {
            events: &["save_profile_image", "remove_profile_image"],
            reason: "The browser owns the uploaded image bytes and their Media upload proof; AI Connect cannot supply or remove that browser-held artifact." },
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
    heading: &'static str,
    subheading: &'static str,
    image_card: Html,
    profile_card: Html,
}

pub(crate) struct Profile {
    pages: Pages,
    name: String,
    email: String,
    profile_version: i64,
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
            profile_version: 0,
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
        let client = db.get().await?;
        let row = client
            .query_opt(
                "SELECT u.name,i.email,u.version FROM users u JOIN user_identities i ON i.id=u.identity_id WHERE u.tenant_id=$1 AND u.id=$2 AND u.deleted_at IS NULL",
                &[&scope.tenant(), &scope.user()],
            )
            .await?
            .ok_or(Error::Unauthorized)?;
        self.name = row.get(0);
        self.email = row.get(1);
        self.profile_version = row.get(2);
        db.release();
        let landing = self
            .pages
            .contracts
            .read(db, scope, LANDING_READ, &json!({}))
            .await
            .map_err(|error| match error {
                OperationError::Backend(error) => error,
                OperationError::Forbidden => Error::Forbidden,
                _ => Error::Internal,
            })?;
        let landing = &landing["result"];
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
    fn errors_for(&self, field: &str) -> Vec<String> {
        let label = match field {
            "name" => "Name",
            "email" => "Email",
            "password" => "Password",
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
        let email = render(
            &Field::in_form("profile", "email")
                .id("profile-email")
                .kind(InputKind::Email)
                .label(words.get(&crate::record_fields::get("email")))
                .value(&self.email)
                .autocomplete("email")
                .hint("Changing your email marks it as unverified.")
                .errors(self.errors_for("email"))
                .attr("data-debounce", "300"),
        )?;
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
                .hint("Choose what you see after signing in.")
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
                    .hint("PNG, JPEG or WebP, up to 1 MiB.")
                    .immediate(),
            )?,
            has_image: image_url.is_some(),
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
        let profile_body: Html = [name, email, landing].into_iter().collect();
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
            heading: "Profile",
            subheading: "",
            image_card: render(&Card {
                id: crate::contributions::PROFILE_PICTURE.anchor,
                title: crate::contributions::PROFILE_PICTURE.title,
                body: image_form,
                ..Card::default()
            })?,
            profile_card: render(&Card {
                id: crate::contributions::PROFILE_DETAILS.anchor,
                title: crate::contributions::PROFILE_DETAILS.title,
                body: profile_form,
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
        let mut errors = Vec::new();
        let name = self.name.trim();
        if name.is_empty() {
            errors.push(FieldError {
                field: "name",
                message: "can't be blank".into(),
            });
        } else if name.chars().count() > crate::accounts::NAME_MAX {
            errors.push(FieldError {
                field: "name",
                message: "should be at most 255 character(s)".into(),
            });
        }
        let email = self.email.trim();
        if email.is_empty() {
            errors.push(FieldError {
                field: "email",
                message: "can't be blank".into(),
            });
        } else if email.len() > 254
            || email.chars().any(char::is_whitespace)
            || !email
                .split_once('@')
                .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty())
        {
            errors.push(FieldError {
                field: "email",
                message: "must be an email address".into(),
            });
        }
        errors
    }
    async fn save(&mut self, request: &mut LiveRequest<'_, Scope>) -> Result<()> {
        let previous = self.email.clone();
        let outcome = self
            .pages
            .contracts
            .submit(
                request.db,
                &Call {
                    scope: request.scope,
                    credential: request.credential,
                    service: SERVICE,
                    event: "save_profile",
                    contract: crate::profile_agent::UPDATE,
                },
                json!({"version":self.profile_version,"name":self.name,"email":self.email}),
            )
            .await;
        match outcome {
            Ok(saved) => {
                let email_changed = saved["result"]["email_changed"].as_bool().unwrap_or(false);
                let landing = if self.landing == self.saved_landing {
                    Ok(())
                } else {
                    let mut input = json!({"version":self.landing_version});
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
                    Ok(()) => {
                        self.flash
                            .success(if email_changed && self.email != previous {
                                "Profile saved. Your new email address is unverified."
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
                "Your profile picture was not saved. Ask an administrator to configure the private attachment disk under Media storage disks in Administration → System → Settings.",
            ),
            Err(bilibi_media::Error::UnsafeStorageRoot) => self.flash.error(
                "Your profile picture was not saved. Ask an administrator to check the private folder and its permissions under Media storage disks in Administration → System → Settings.",
            ),
            Err(bilibi_media::Error::Database(Error::Unauthorized)) => {
                return Err(Error::Unauthorized)
            }
            Err(_) => self.flash.error("The profile picture could not be stored."),
        }
        Ok(())
    }

    async fn remove_image(&mut self, db: &mut Db, scope: &Scope) -> Result<()> {
        match self.pages.users.remove_profile_image(db, scope).await {
            Ok(()) => {
                self.uploads.clear(PROFILE_IMAGE_UPLOAD);
                self.flash.success("Profile picture removed.");
            }
            Err(bilibi_media::Error::Database(Error::Unauthorized)) => {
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
                    "remove_profile_image" => self.remove_image(request.db, request.scope).await?,
                    action @ ("validate" | "save_profile") => {
                        if !self.loaded {
                            self.load(request.db, request.scope).await?;
                        }
                        let fields = bilibi_ui::params::form_values_checked(
                            value,
                            "profile",
                            bilibi_ui::params::FIELD_LIMIT,
                        )
                        .map_err(bilibi_database::Error::refused)?;
                        self.name = fields.get("name").cloned().unwrap_or_default();
                        self.email = fields.get("email").cloned().unwrap_or_default();
                        self.landing = fields.get("landing_menu_id").cloned().unwrap_or_default();
                        self.errors = self.validate();
                        self.flash.clear();
                        if action == "save_profile" && self.errors.is_empty() {
                            self.save(&mut request).await?;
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
    source = r#"<div class="flex items-center gap-3"><span class="shrink-0">{{ preview|safe }}</span>{% if !has_image %}<span class="text-xs text-ink-muted">You see your initials until you upload a picture.</span>{% endif %}</div><div class="mt-3">{{ input|safe }}</div>"#,
    ext = "html"
)]
struct ProfileImageFields {
    preview: Html,
    input: Html,
    has_image: bool,
}
