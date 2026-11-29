//! The Brand page (`/admin/brand`, under Administration › Customisations):
//! the installation's name, logo and accent colour, read first and changed in
//! place. A name or accent change is the `base.branding.set` or
//! `base.branding.restore` contract agents call (`PageContracts::submit`),
//! which rechecks the capability in its own transaction. The logo is the
//! settings editor's image control mounted as a panel
//! (`bilibi_settings_editor::IMAGE_EMBED`): a contract takes no file bytes, so
//! a chosen image is stored and named by the one path that already does it,
//! the Logo row of System Settings, drawn here. A saved change reloads the
//! page, so the top bar, the tab and the accent around it show the brand just
//! saved.
use crate::{operations, Branding, LOGO_KEY, NAME_MAX_CHARS};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{
        LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, MountFuture, Page, PageBody,
        PageFuture, PageRequest, PanelSpec,
    },
    Accent, AccentPicker, Brand, BrandPreview, Card, CommitStates, CommitStatus, Fact, Facts,
    FlashMap, Header, Html, IdentityImage, InlineEdit, InlineField, LivePanelAnchor,
    SectionHeading, StatusKind, NO_FLASH, PRODUCT,
};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc};

pub(crate) const INDEX: &str = "/admin/brand";
pub(crate) const PAGES: &str = "base/branding.pages";
/// The line under the page title, shared with `Page::description` so page search matches it.
const DESCRIPTION: &str =
    "Set the name, logo and accent colour shown on sign-in pages, in the top bar and in email.";
const DENIED: &str = "You do not have permission to change the brand.";
const SAVED: &str = "Saved.";
/// The element the logo panel is mounted on.
const LOGO_PANEL: &str = "brand-logo-panel";

/// The module's page adapter; every field is shared by mounted states.
#[derive(Clone)]
pub(crate) struct Pages {
    pub branding: Arc<Branding>,
    pub contracts: Arc<PageContracts>,
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}{% import "feedback.html" as feedback %}<div data-shared-ui>{% call feedback::flash_group(messages=flash) %}{% endcall %}{% call ui::page(id="brand-page", variant=bilibi_ui::PageVariant::Detail) %}{{ header }}{% call ui::stack(parts=sections) %}{% endcall %}{% endcall %}</div>"#,
    ext = "html"
)]
struct View<'a> {
    flash: FlashMap<'a>,
    header: Html,
    sections: Vec<Html>,
}

/// The Logo fact's value for a reader who cannot open the logo control: the
/// logo in effect beside what it is.
#[derive(Template)]
#[template(
    source = r#"<div class="mt-1.5 flex flex-wrap items-center gap-3">{% if !preview.is_empty() %}<span class="shrink-0">{{ preview }}</span>{% endif %}<span>{{ state }}</span></div>"#,
    ext = "html"
)]
struct LogoShown<'a> {
    preview: Html,
    state: &'a str,
}

/// A contract's answer as the page reports it: done, or the sentence to show.
fn outcome(
    result: std::result::Result<Value, ContractError>,
) -> Result<std::result::Result<(), String>> {
    Ok(match result {
        Ok(_) => Ok(()),
        Err(ContractError::Backend(
            error @ (Error::Unauthorized | Error::StepUpRequired { .. }),
        )) => return Err(error),
        Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
            Err(DENIED.into())
        }
        Err(ContractError::InvalidInput(fields)) => Err(fields
            .into_values()
            .flatten()
            .collect::<Vec<_>>()
            .join("; ")),
        Err(_) => Err(
            "The change was not saved. Try again, and tell your administrator if it keeps failing."
                .into(),
        ),
    })
}

struct Editor {
    pages: Pages,
    statuses: CommitStates,
    flash: Option<(StatusKind, String)>,
    /// Whether the reader may open the settings editor's logo control, as the
    /// last render found; it decides `panels`.
    logo_panel: bool,
}

impl Editor {
    fn new(pages: Pages) -> Self {
        Self {
            pages,
            statuses: CommitStates::default(),
            flash: None,
            logo_panel: false,
        }
    }

    fn refuse(&mut self, message: impl Into<String>) {
        self.flash = Some((StatusKind::Error, message.into()));
    }

    /// One contract call for `event`: done, or the sentence that says why not.
    async fn submit(
        &mut self,
        request: &LiveRequest<'_, Scope>,
        event: &str,
        contract: &'static str,
        input: Value,
    ) -> Result<std::result::Result<(), String>> {
        let call = Call {
            scope: request.scope,
            credential: request.credential,
            service: PAGES,
            event,
            contract,
        };
        outcome(self.pages.contracts.submit(&call, input).await)
    }

    /// Handles one event. `true` means a change was saved, so the page
    /// reloads to draw the brand around it.
    async fn event(&mut self, request: &LiveRequest<'_, Scope>, value: &Value) -> Result<bool> {
        let get = |key: &str| value.get(key).and_then(Value::as_str);
        let event = get("type").ok_or(Error::Invalid)?;
        if event == "clear-flash" {
            if self
                .flash
                .as_ref()
                .is_some_and(|(kind, _)| Some(kind.name()) == get("key"))
            {
                self.flash = None;
            }
            return Ok(false);
        }
        // Every other event changes the brand: check that first, with the
        // page's own words. The contract rechecks in its transaction.
        let allowed = {
            let client = self.pages.branding.db.get().await?;
            operations::may_manage(&client, request.scope).await?
        };
        if !allowed {
            self.statuses.clear_saved();
            self.refuse(DENIED);
            return Ok(false);
        }
        self.flash = None;
        let result = match event {
            "save_field" => {
                if get("field") != Some("name") {
                    return Err(Error::Invalid);
                }
                let submitted = get("value").unwrap_or_default().trim();
                let result = if submitted.is_empty() {
                    self.submit(
                        request,
                        event,
                        "base.branding.restore",
                        json!({"item": "name"}),
                    )
                    .await?
                } else {
                    self.submit(
                        request,
                        event,
                        "base.branding.set",
                        json!({"name": submitted}),
                    )
                    .await?
                };
                // A refused name stays beside its fact, with the draft kept.
                if let Err(message) = &result {
                    let status = if message == DENIED {
                        CommitStatus::Error(DENIED.into())
                    } else {
                        CommitStatus::refusal("name", submitted, &[message])
                    };
                    self.statuses.put("name", status);
                    return Ok(false);
                }
                result
            }
            "set_accent" => {
                let accent = get("key").and_then(Accent::parse).ok_or(Error::Invalid)?;
                let current = {
                    let client = self.pages.branding.db.get().await?;
                    self.pages.branding.accent(&**client).await?
                };
                if accent == current {
                    return Ok(false);
                }
                // The default accent is no setting at all, as a restore leaves it.
                if accent == Accent::default() {
                    self.submit(
                        request,
                        event,
                        "base.branding.restore",
                        json!({"item": "accent"}),
                    )
                    .await?
                } else {
                    self.submit(
                        request,
                        event,
                        "base.branding.set",
                        json!({"accent": accent.as_str()}),
                    )
                    .await?
                }
            }
            _ => return Err(Error::Invalid),
        };
        Ok(match result {
            Ok(()) => true,
            Err(message) => {
                self.refuse(message);
                false
            }
        })
    }

    async fn render(&mut self, scope: &Scope) -> Result<String> {
        let branding = self.pages.branding.clone();
        let (brand, logo_set, edits) = {
            let client = branding.db.get().await?;
            let stored = branding.stored(&**client).await?;
            let logo = branding.logo_url(&**client, stored.logo).await?;
            let edits = operations::may_manage(&client, scope).await?;
            // The logo control is the settings editor's: it opens to people
            // who may also manage platform settings, as its row does.
            self.logo_panel = edits
                && bilibi_authz::effective_capabilities(&**client, scope)
                    .await?
                    .contains(bilibi_settings_editor::GLOBAL_MANAGE);
            (
                Brand {
                    name: stored.name,
                    logo,
                    accent: stored.accent,
                },
                stored.logo.is_some(),
                edits,
            )
        };

        let mut name = InlineField::new("brand-name", "name", "Name", &brand.name)
            .allow_empty()
            .placeholder(PRODUCT)
            .hint(format!(
                "Up to {NAME_MAX_CHARS} characters. Leave it empty to show {PRODUCT}."
            ))
            .status(self.statuses.get("name"));
        if !edits {
            name = name.readonly();
        }
        let mut identity = render(SectionHeading {
            title: "Name and logo",
            ..SectionHeading::default()
        })?;
        let logo = if self.logo_panel {
            render(LivePanelAnchor { id: LOGO_PANEL })?
        } else {
            let (preview, state) = match (brand.logo.as_deref(), logo_set) {
                (Some(url), _) => (
                    render(IdentityImage::company(Some(url)).preview())?,
                    "Current logo",
                ),
                (None, true) => (Html::EMPTY, "The logo cannot be shown."),
                (None, false) => (Html::EMPTY, "No logo yet."),
            };
            render(LogoShown { preview, state })?
        };
        identity.push(&render(Facts {
            id: "brand-facts",
            items: vec![
                Fact {
                    title: "Name",
                    id: "brand-name-fact",
                    value: render(InlineEdit { field: name })?,
                },
                Fact {
                    title: "Logo",
                    id: "brand-logo",
                    value: logo,
                },
            ],
        })?);

        let mut accent = render(SectionHeading {
            title: "Accent colour",
            description: "Choose the colour of buttons, the current menu item and selections.",
            ..SectionHeading::default()
        })?;
        accent.push(&render(AccentPicker {
            id: "brand-accent",
            label: "Accent colour",
            event: "set_accent",
            value: brand.accent,
            disabled: !edits,
        })?);

        let mut preview = render(SectionHeading {
            title: "Preview",
            description: "Check the brand in the light and dark themes.",
            ..SectionHeading::default()
        })?;
        preview.push(&render(BrandPreview {
            id: "brand-preview",
            brand: &brand,
        })?);

        let sections = vec![
            render(Card {
                id: "brand-identity-card",
                body: identity,
                ..Card::default()
            })?,
            render(Card {
                id: "brand-accent-card",
                body: accent,
                ..Card::default()
            })?,
            render(Card {
                id: "brand-preview-card",
                body: preview,
                ..Card::default()
            })?,
        ];
        let mut messages = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => messages.success = message,
                StatusKind::Error => messages.error = message,
                StatusKind::Warning => messages.warning = message,
                StatusKind::Info => messages.info = message,
            }
        }
        View {
            flash: messages,
            header: render(Header {
                title: Html::text("Brand"),
                subtitle: DESCRIPTION,
                ..Header::default()
            })?,
            sections,
        }
        .render()
        .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for Editor {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let before = self.flash.clone();
            if let LiveInput::Event(value) = request.input {
                if self.event(&request, value).await? {
                    return Ok(LiveBody {
                        redirect: Some(INDEX.into()),
                        flash: Some((StatusKind::Success, SAVED.into())),
                        ..LiveBody::default()
                    });
                }
            }
            let html = self.render(request.scope).await?;
            let notice = match &self.flash {
                Some((_, message)) if self.flash != before => message.clone(),
                _ => String::new(),
            };
            Ok(LiveBody {
                html,
                notice,
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
    fn panels(&self) -> Vec<PanelSpec> {
        if !self.logo_panel {
            return Vec::new();
        }
        vec![PanelSpec {
            id: LOGO_PANEL.into(),
            embed: bilibi_settings_editor::IMAGE_EMBED.into(),
            path: HashMap::from([
                ("panel".into(), LOGO_PANEL.into()),
                ("key".into(), LOGO_KEY.into()),
            ]),
            query: HashMap::from([("return".into(), INDEX.into())]),
        }]
    }
}

impl Page<Scope, Error> for Pages {
    fn description(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some(DESCRIPTION)
    }
    fn title(&self, operation: &str) -> Option<&'static str> {
        (operation == "index").then_some("Brand")
    }
    fn render<'a>(&'a self, request: PageRequest<'a, Scope>) -> PageFuture<'a, Error> {
        Box::pin(async move {
            let scope = request.scope.ok_or(Error::Unauthorized)?;
            if request.operation != "index" {
                return Err(Error::NotFound);
            }
            Ok(PageBody {
                html: Editor::new(self.clone()).render(scope).await?,
                live: true,
                title: None,
            })
        })
    }
    fn mount<'a>(&'a self, request: PageRequest<'a, Scope>) -> MountFuture<'a, Scope, Error> {
        Box::pin(async move {
            Ok(match request.operation {
                "index" => {
                    Some(Box::new(Editor::new(self.clone())) as Box<dyn LiveState<Scope, Error>>)
                }
                _ => None,
            })
        })
    }
}
