//! The image-setting embed (`settings.image`): one Global image setting as a
//! control its owner's page places beside the thing the image belongs to, so
//! an installation's logo is changed on its Brand page. The setting has no
//! System Settings row: its owner contributes an `ImagePanel`, which names
//! the control and the capability that opens it. The file input, the Media
//! check and the Settings write are the ones an image row uses, served by
//! this module's page service.
//!
//! A host page mounts it as a panel: `PanelSpec { id: "brand-logo-panel",
//! embed: IMAGE_EMBED, path: {"panel": "brand-logo-panel", "key":
//! "branding.logo"}, query: {"return": "/admin/brand"} }` (the Brand page's
//! own spec, written out in `README.md`), with `panel` the spec's own element
//! id, `key` a Global setting that has an `ImagePanel`, and `return` the
//! host page's own path. A saved change reloads `return` with one "Saved."
//! message, so the host draws the new image wherever it shows it; a refusal
//! stays in the panel. The embed opens to the platform operator; the panel
//! draws only for a holder of its `ImagePanel` capability and each write asks
//! `authorize_operator` for it again, before the file is stored and in the
//! setting's transaction, so a reader who may not change the setting gets an
//! empty anchor and no control.
use crate::{
    web::{Core, IMAGE_TYPES, IMAGE_UPLOAD, PAGES},
    ImagePanel, ImageSetting,
};
use askama::Template;
use bilibi_agent_api::page::Call;
use bilibi_authz::{authorize_operator, effective_capabilities};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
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

/// Stores a chosen file in Media as `image`'s asset, or says why it was not
/// stored. Shared by a settings image row and the embed.
pub(crate) async fn store(
    core: &Core,
    db: &mut Db,
    scope: &Scope,
    image: &ImageSetting,
    file: UploadedFile,
) -> std::result::Result<bilibi_media::Asset, &'static str> {
    let stored = core
        .media
        .put_public_raster_image(
            db,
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
    asset: Option<i64>,
    url: Option<String>,
}

struct Panel {
    core: Arc<Core>,
    id: String,
    key: &'static str,
    setting: &'static ImagePanel,
    back: String,
    notice: Option<String>,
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

/// Mounts the panel for `key`, refusing a setting that has no `ImagePanel`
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
    let (key, setting) = request
        .path
        .get("key")
        .and_then(|key| core.panels.get_key_value(key.as_str()))
        .map(|(key, setting)| (*key, *setting))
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
            UploadSpec::new(IMAGE_UPLOAD, setting.image.max_bytes).accept(IMAGE_TYPES),
        )),
        core,
        id,
        key,
        setting,
        back,
        notice: None,
    }))
}

impl Panel {
    /// The setting as this actor may see it now; `None` when the actor does
    /// not hold its capability. No decision is logged: an empty anchor is not
    /// an access attempt.
    async fn shown(&self, db: &Db, scope: &Scope) -> Result<Option<Shown>> {
        let client = db.get().await?;
        if !effective_capabilities(&**client, scope)
            .await?
            .contains(self.setting.capability)
        {
            return Ok(None);
        }
        let asset = self
            .core
            .settings
            .get_global(&**client, self.key)
            .await?
            .as_i64();
        let url = match asset {
            Some(asset) => self
                .core
                .media
                .stream_url(&**client, scope, asset)
                .await
                .ok(),
            None => None,
        };
        Ok(Some(Shown { asset, url }))
    }

    /// Asks the setting's capability again (logged), with operator standing.
    /// `false` leaves the refusal in `notice`.
    async fn writable(&mut self, db: &Db, scope: &Scope) -> Result<bool> {
        let client = db.get().await?;
        match authorize_operator(&**client, scope, self.setting.capability).await {
            Ok(_) => Ok(true),
            Err(Error::Forbidden) => {
                self.notice = Some(bilibi_ui::forbidden("change this image"));
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// Stores the chosen file and names it in the setting. `true` when saved.
    async fn save(&mut self, db: &mut Db, scope: &Scope, credential: &str) -> Result<bool> {
        if !self.writable(db, scope).await? {
            return Ok(false);
        }
        let Some(file) = self.uploads.consume(IMAGE_UPLOAD).into_iter().next() else {
            self.notice = Some("Choose a PNG, JPEG or WebP image first.".into());
            return Ok(false);
        };
        let asset = store(&self.core, db, scope, &self.setting.image, file).await;
        let asset = match asset {
            Ok(asset) => asset,
            Err(message) => {
                self.notice = Some(message.into());
                return Ok(false);
            }
        };
        self.write(
            db,
            scope,
            credential,
            "save_image_setting",
            crate::operator_agent::IMAGE_SET,
            json!({ "key": self.key, "asset_id": asset.id }),
        )
        .await
    }

    /// Puts `asset` in the setting, or clears it, asking the capability again
    /// in the write's own transaction. `true` when saved.
    async fn write(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
    ) -> Result<bool> {
        let call = Call {
            scope,
            credential,
            service: PAGES,
            event,
            contract,
        };
        match self
            .core
            .contracts
            .submit(db, &call, input)
            .await
            .map_err(crate::operator_agent::map_page_error)
        {
            Ok(_) => Ok(true),
            Err(Error::Unauthorized) => Err(Error::Unauthorized),
            Err(Error::Forbidden) => {
                self.notice = Some(bilibi_ui::forbidden("change this image"));
                Ok(false)
            }
            Err(_) => {
                self.notice = Some("Could not save the image, so try again.".into());
                Ok(false)
            }
        }
    }

    async fn html(&self, db: &Db, scope: &Scope) -> Result<String> {
        let notice = match &self.notice {
            Some(message) => render(PanelNotice {
                id: &format!("{}-notice", self.id),
                kind: NoticeKind::Error,
                dismiss_event: "dismiss_image_notice",
                class: "mt-1.5 mb-2",
                body: Html::text(message),
            })?,
            None => Html::EMPTY,
        };
        let Some(shown) = self.shown(db, scope).await? else {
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
        let word = self.setting.label.to_lowercase();
        let (preview, state) = match (shown.url.as_deref(), shown.asset) {
            (Some(url), _) => (
                render(IdentityImage::company(Some(url)).preview())?,
                format!("Current {word}"),
            ),
            (None, Some(_)) => (
                Html::EMPTY,
                format!("Cannot show the {word}, so choose the image again."),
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
            let mut announced = None;
            if let LiveInput::Event(value) = request.input {
                self.notice = None;
                let saved = match value.get("type").and_then(Value::as_str) {
                    Some("save_image_setting") => {
                        self.save(request.db, request.scope, request.credential)
                            .await?
                    }
                    Some("remove_image_setting") => {
                        self.uploads.clear(IMAGE_UPLOAD);
                        if self.writable(request.db, request.scope).await? {
                            self.write(
                                request.db,
                                request.scope,
                                request.credential,
                                "remove_image_setting",
                                crate::operator_agent::IMAGE_REMOVE,
                                json!({ "key": self.key }),
                            )
                            .await?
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
                announced = self
                    .notice
                    .as_deref()
                    .map(|message| (StatusKind::Error, message.to_owned()));
            }
            Ok(LiveBody {
                html: self.html(request.db, request.scope).await?,
                notice: announced,
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
    fn uploads(&mut self) -> Option<&mut Uploads> {
        Some(&mut self.uploads)
    }
}
