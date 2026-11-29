//! The image-setting embed (`settings.image`): one Global image setting as a
//! control another page places beside the thing the image belongs to, so an
//! installation's logo is changed on its Brand page and not only in its
//! System Settings row. It is that row's editor without the table: the same
//! file input, the same Media check and the same Settings write under the
//! same checks, served by this module's page service.
//!
//! A host page mounts it as a panel: `PanelSpec { id: "brand-logo", embed:
//! image_panel::EMBED, path: {"panel": "brand-logo", "key": "branding.logo"},
//! query: {"return": "/admin/brand"} }`, with `panel` the spec's own element
//! id, `key` a Global setting that has an `ImageSetting`, and `return` the
//! host page's own path. A saved change reloads `return` with one "Saved."
//! message, so the host draws the new image wherever it shows it; a refusal
//! stays in the panel. The embed's access is the route's, and each write asks
//! `authorize_operator` again and rebuilds the field plan, so a reader who may
//! not change the setting gets an empty anchor and no control.
use crate::{
    form,
    web::{Core, IMAGE_TYPES, IMAGE_UPLOAD},
    ImageSetting, GLOBAL_MANAGE,
};
use askama::Template;
use bilibi_authz::authorize_operator;
use bilibi_database::{Error, Result};
use bilibi_settings::Target;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageRequest},
    upload::UploadedFile,
    Button, Form, Html, IdentityImage, NoticeKind, PanelNotice, StatusKind, UploadSpec, Uploads,
};
use serde_json::{json, Value};
use std::sync::Arc;

/// The embed's contribution id, which a host names in its `PanelSpec`.
pub const EMBED: &str = "base/settings_editor.image-setting";
const SAVED: &str = "Saved.";
const DENIED: &str = "You do not have permission to change this image.";

/// Stores a chosen file in Media as `image`'s asset, or says why it was not
/// stored. Shared by the System Settings row and the embed.
pub(crate) async fn store(
    core: &Core,
    client: &mut tokio_postgres::Client,
    scope: &Scope,
    image: &ImageSetting,
    file: UploadedFile,
) -> std::result::Result<bilibi_media::Asset, &'static str> {
    let stored = core
        .media
        .put_public_raster_image(
            client,
            scope,
            image.directory,
            bilibi_media::Upload {
                filename: file.name,
                bytes: file.bytes,
            },
            image.max_bytes,
        )
        .await;
    match stored {
        Ok(asset) => Ok(asset),
        Err(bilibi_media::Error::DisallowedType | bilibi_media::Error::InvalidUpload) => {
            Err("That file is not a PNG, JPEG or WebP image.")
        }
        Err(bilibi_media::Error::InvalidSize) => Err("That image is empty or too large."),
        Err(_) => Err("The image could not be stored."),
    }
}

/// What the panel draws of its setting, read for this actor now.
struct Shown {
    label: &'static str,
    asset: Option<i64>,
    url: Option<String>,
}

struct Panel {
    core: Arc<Core>,
    id: String,
    key: &'static str,
    image: &'static ImageSetting,
    back: String,
    notice: Option<&'static str>,
    uploads: Uploads,
}

#[derive(Template)]
#[template(
    source = r#"<div id="{{ id }}" data-target="{{ id }}">{{ notice }}{% if shown %}<div class="mt-1.5 flex flex-wrap items-center gap-3">{% if !preview.is_empty() %}<span class="shrink-0">{{ preview }}</span>{% endif %}<span>{{ state }}</span>{{ remove }}</div><div class="mt-2">{{ form }}</div>{% endif %}</div>"#,
    ext = "html"
)]
struct View<'a> {
    id: &'a str,
    notice: Html,
    /// False for a reader the setting is withheld from: the root alone.
    shown: bool,
    preview: Html,
    state: String,
    remove: Html,
    form: Html,
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

/// Mounts the panel for `key`, refusing a setting that is not a Global image
/// and a `return` that is not a path of this site.
pub(crate) fn mount(
    core: Arc<Core>,
    request: &PageRequest<'_, Scope>,
) -> Result<Box<dyn LiveState<Scope, Error>>> {
    let id = request
        .path
        .get("panel")
        .filter(|id| !id.is_empty() && id.len() <= 128)
        .ok_or(Error::Invalid)?
        .clone();
    let (key, image) = request
        .path
        .get("key")
        .and_then(|key| core.images.get_key_value(key.as_str()))
        .map(|(key, image)| (*key, *image))
        .ok_or(Error::Invalid)?;
    let back = request
        .query
        .get("return")
        .filter(|path| {
            path.starts_with('/')
                && !path.starts_with("//")
                && !path.contains(['\\', '?', '#'])
                && path.len() <= 200
        })
        .ok_or(Error::Invalid)?
        .clone();
    if request.path.len() != 2 || request.query.len() != 1 {
        return Err(Error::Invalid);
    }
    Ok(Box::new(Panel {
        uploads: Uploads::new(std::iter::once(
            UploadSpec::new(IMAGE_UPLOAD, image.max_bytes).accept(IMAGE_TYPES),
        )),
        core,
        id,
        key,
        image,
        back,
        notice: None,
    }))
}

impl Panel {
    /// The setting as this actor may see it now; `None` when it is withheld
    /// or is not a Global setting.
    async fn shown(&self, scope: &Scope) -> Result<Option<Shown>> {
        let client = self.core.db.get().await?;
        let plan = form::plan(&**client, &self.core.settings, scope, Target::Global).await?;
        let Some(field) = plan.field(self.key) else {
            return Ok(None);
        };
        let asset = field.value.as_i64();
        let url = match asset {
            Some(asset) => self
                .core
                .media
                .stream_url(&**client, scope, asset)
                .await
                .ok(),
            None => None,
        };
        Ok(Some(Shown {
            label: field.editor.label,
            asset,
            url,
        }))
    }

    /// Asks the route capability again (logged) and that the field is still
    /// this actor's to change. `false` leaves the refusal in `notice`.
    async fn writable(&mut self, scope: &Scope) -> Result<bool> {
        let client = self.core.db.get().await?;
        match authorize_operator(&**client, scope, GLOBAL_MANAGE).await {
            Ok(_) => {}
            Err(Error::Forbidden) => {
                self.notice = Some(DENIED);
                return Ok(false);
            }
            Err(error) => return Err(error),
        }
        let plan = form::plan(&**client, &self.core.settings, scope, Target::Global).await?;
        if plan.field(self.key).is_none() {
            self.notice = Some(DENIED);
            return Ok(false);
        }
        Ok(true)
    }

    /// Stores the chosen file and names it in the setting. `true` when saved.
    async fn save(&mut self, scope: &Scope) -> Result<bool> {
        if !self.writable(scope).await? {
            return Ok(false);
        }
        let Some(file) = self.uploads.consume(IMAGE_UPLOAD).into_iter().next() else {
            self.notice = Some("Choose a PNG, JPEG or WebP image first.");
            return Ok(false);
        };
        let mut client = self.core.db.get().await?;
        let asset = match store(&self.core, &mut client, scope, self.image, file).await {
            Ok(asset) => asset,
            Err(message) => {
                self.notice = Some(message);
                return Ok(false);
            }
        };
        self.write(&mut client, scope, Some(asset.id)).await
    }

    /// Puts `asset` in the setting, or clears it. `true` when saved.
    async fn write(
        &mut self,
        client: &mut tokio_postgres::Client,
        scope: &Scope,
        asset: Option<i64>,
    ) -> Result<bool> {
        let mut tx = self
            .core
            .boundary
            .begin(client, scope.mutation_context("settings.global.save"))
            .await?;
        let written = match asset {
            Some(asset) => {
                self.core
                    .settings
                    .put(&mut tx, scope, Target::Global, self.key, json!(asset))
                    .await
            }
            None => {
                self.core
                    .settings
                    .delete(&mut tx, scope, Target::Global, self.key)
                    .await
            }
        };
        let committed = match written {
            Ok(()) => tx.commit().await,
            Err(error) => Err(error),
        };
        match committed {
            Ok(()) => Ok(true),
            Err(Error::Unauthorized) => Err(Error::Unauthorized),
            Err(Error::Forbidden) => {
                self.notice = Some(DENIED);
                Ok(false)
            }
            Err(_) => {
                self.notice = Some("The image was not saved. Try again.");
                Ok(false)
            }
        }
    }

    async fn html(&self, scope: &Scope) -> Result<String> {
        let notice = match self.notice {
            Some(message) => render(PanelNotice {
                id: &format!("{}-notice", self.id),
                kind: NoticeKind::Error,
                dismiss_event: "dismiss_image_notice",
                class: "mt-1.5 mb-2",
                body: Html::text(message),
            })?,
            None => Html::EMPTY,
        };
        let Some(shown) = self.shown(scope).await? else {
            return View {
                id: &self.id,
                notice,
                shown: false,
                preview: Html::EMPTY,
                state: String::new(),
                remove: Html::EMPTY,
                form: Html::EMPTY,
            }
            .render()
            .map_err(|_| Error::Internal);
        };
        let word = shown.label.to_lowercase();
        let (preview, state) = match (shown.url.as_deref(), shown.asset) {
            (Some(url), _) => (
                render(IdentityImage::company(Some(url)).preview())?,
                format!("Current {word}"),
            ),
            (None, Some(_)) => (
                Html::EMPTY,
                format!("The {word} cannot be shown. Choose the image again."),
            ),
            (None, None) => (Html::EMPTY, format!("No {word} yet.")),
        };
        let remove = if shown.asset.is_some() {
            render(Button {
                id: &format!("{}-remove", self.id),
                button_type: "button",
                event: "remove_image_setting",
                working: "Removing…",
                body: Html::text(&format!("Remove {word}")),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };
        let input = render(
            self.uploads
                .input(IMAGE_UPLOAD, format!("{}-input", self.id))
                .label(if shown.asset.is_some() {
                    format!("Change {word}")
                } else {
                    format!("Add {word}")
                })
                .hint("PNG, JPEG or WebP, up to 1 MiB.")
                .wrapper_class("min-w-0")
                .immediate(),
        )?;
        let form = render(Form {
            id: &format!("{}-form", self.id),
            event: "save_image_setting",
            body: input,
            ..Form::default()
        })?;
        View {
            id: &self.id,
            notice,
            shown: true,
            preview,
            state,
            remove,
            form,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for Panel {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            if let LiveInput::Event(value) = request.input {
                self.notice = None;
                let saved = match value.get("type").and_then(Value::as_str) {
                    Some("save_image_setting") => self.save(request.scope).await?,
                    Some("remove_image_setting") => {
                        self.uploads.clear(IMAGE_UPLOAD);
                        if self.writable(request.scope).await? {
                            let mut client = self.core.db.get().await?;
                            self.write(&mut client, request.scope, None).await?
                        } else {
                            false
                        }
                    }
                    Some("dismiss_image_notice") => false,
                    _ => return Err(Error::Invalid),
                };
                if saved {
                    return Ok(LiveBody {
                        redirect: Some(self.back.clone()),
                        flash: Some((StatusKind::Success, SAVED.into())),
                        ..LiveBody::default()
                    });
                }
            }
            Ok(LiveBody {
                html: self.html(request.scope).await?,
                notice: self.notice.unwrap_or_default().to_owned(),
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
    fn uploads(&mut self) -> Option<&mut Uploads> {
        Some(&mut self.uploads)
    }
}
