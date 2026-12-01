//! `/settings/appearance`: the
//! signed-in account's theme, language and region, and time zone display. The
//! form raises `save` as a choice changes; only fields whose submitted value
//! differs from the stored one are written, each through
//! `UserService::save_preference`, and the flash names what did and did not
//! save. Identity is the session alone, so a submitted value cannot name
//! another account.
use crate::{PreferenceError, Presentation, UserService};
use askama::Template;
use bilibi_agent_api::{
    page::{Call, PageContracts},
    Error as ContractError,
};
use bilibi_currency::Currency;
use bilibi_database::Db;
use bilibi_database::Error;
use bilibi_security::Scope;
use bilibi_ui::{
    page::{Change, LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    Choice, Combobox, Field, FlashGroup, FlashMap, Header, Html, InputKind,
};
use serde_json::json;
use std::sync::Arc;

const SAVED: &str = "Settings saved.";
const THEME_CHOICES: [(&str, &str, &str); 3] = [
    ("light", "Light", "Light background and dark text."),
    ("dark", "Dark", "Dark background and light text."),
    (
        "system",
        "System",
        "Follow this device’s light or dark setting.",
    ),
];
const MODE_CHOICES: [(&str, &str); 3] = [
    ("company", "Company time"),
    ("local", "This device's local time"),
    ("utc", "UTC (no conversion)"),
];

struct ThemeChoice {
    value: &'static str,
    label: &'static str,
    detail: &'static str,
    checked: bool,
}

#[derive(Template)]
#[template(path = "appearance.html")]
struct AppearanceView {
    flash: Html,
    header: Html,
    current: bilibi_ui::SettingsTab,
    heading: &'static str,
    subheading: &'static str,
    themes: Vec<ThemeChoice>,
    locale: Html,
    timezone: Html,
    display_currency: Html,
}

/// What the page shows: the stored values, the installation default the
/// locale prompt names, and the current ISO 4217 choices for display currency.
pub struct Stored {
    presentation: Presentation,
    installation_locale: &'static str,
    display_currency: String,
    currencies: Vec<Currency>,
}

impl Stored {
    pub async fn load(db: &Db, users: &UserService, scope: &Scope) -> Result<Self, Error> {
        let client = db.get().await?;
        let presentation = crate::presentation(users, &**client, scope).await?;
        let installation = users.locales.resolve_global(&**client, scope, None).await?;
        let display = users.currencies.display_currency(&**client, scope).await?;
        let mut currencies = users.currencies.current(&**client, scope).await?;
        // Keep a previously chosen currency readable and replaceable even if
        // ISO later withdraws it.
        if let Some(selected) = display.as_ref().filter(|currency| currency.withdrawn) {
            currencies.insert(0, selected.clone());
        }
        Ok(Self {
            presentation,
            installation_locale: installation.locale,
            display_currency: display.map_or_else(String::new, |currency| currency.code),
            currencies,
        })
    }
}

pub fn render(stored: &Stored, flash: FlashMap<'_>) -> Result<String, Error> {
    let fragment = |rendered: askama::Result<Html>| rendered.map_err(|_| Error::Internal);
    let presentation = &stored.presentation;
    let mut locales: Vec<_> = bilibi_locale::SUPPORTED
        .iter()
        .map(|entry| (format!("{} ({})", entry.label, entry.code), entry.code))
        .collect();
    locales.sort();
    let view = AppearanceView {
        flash: fragment(Html::render(&FlashGroup {
            id: "flash-group",
            flash,
        }))?,
        header: fragment(Html::render(&Header {
            title: Html::text("My settings"),
            subtitle: "",
            title_actions: Html::EMPTY,
            actions: Html::EMPTY,
        }))?,
        current: bilibi_ui::SettingsTab::Appearance,
        heading: "Theme",
        subheading: "Choose your theme, language, region, time display and display currency.",
        themes: THEME_CHOICES
            .map(|(value, label, detail)| ThemeChoice {
                value,
                label,
                detail,
                checked: presentation.theme == value,
            })
            .into(),
        locale: fragment(Html::render(
            &Field::named("appearance[locale]")
                .id(crate::contributions::LANGUAGE.anchor)
                .kind(InputKind::Select)
                .label(crate::contributions::LANGUAGE.title)
                .value(presentation.own_locale)
                .prompt(format!(
                    "Use installation default ({})",
                    bilibi_locale::label(stored.installation_locale)
                ))
                .options(
                    locales
                        .into_iter()
                        .map(|(label, code)| Choice::new(label, code))
                        .collect(),
                ),
        ))?,
        timezone: fragment(Html::render(
            &Field::named("appearance[timezone_mode]")
                .id(crate::contributions::TIME_ZONE.anchor)
                .kind(InputKind::Select)
                .label(crate::contributions::TIME_ZONE.title)
                .value(presentation.mode.as_str())
                .options(
                    MODE_CHOICES
                        .map(|(value, label)| Choice::new(label, value))
                        .into(),
                )
                .hint("Choose which time zone to use for dates and times."),
        ))?,
        display_currency: fragment(Html::render(
            &Combobox::new(
                crate::contributions::DISPLAY_CURRENCY.anchor,
                "appearance[display_currency]",
            )
            .label(crate::contributions::DISPLAY_CURRENCY.title)
            .options(stored.currencies.iter().map(Currency::choice).collect())
            .value(&stored.display_currency)
            .placeholder("Choose a currency")
            .hint("Show live-rate amounts in this currency beside each record's own currency. Leave empty to follow each record.")
            .wrapper_class("mb-0"),
        ))?,
    };
    view.render().map_err(|_| Error::Internal)
}

/// The values of the form; a field that is absent is not changed.
#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
enum Event {
    Save {
        #[serde(rename = "appearance[theme]")]
        theme: Option<String>,
        #[serde(rename = "appearance[locale]")]
        locale: Option<String>,
        #[serde(rename = "appearance[timezone_mode]")]
        timezone_mode: Option<String>,
        #[serde(rename = "appearance[display_currency]")]
        display_currency: Option<String>,
    },
    ClearFlash {
        key: String,
    },
}

pub struct AppearancePage {
    pub users: Arc<UserService>,
    pub contracts: Arc<PageContracts>,
    pub stored: Stored,
    notice: Notice,
    recipient: Change,
    forwarding: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Default)]
struct Notice {
    success: bool,
    error: String,
}

impl AppearancePage {
    pub fn new(
        users: Arc<UserService>,
        contracts: Arc<PageContracts>,
        stored: Stored,
        scope: &Scope,
    ) -> Self {
        Self {
            users,
            contracts,
            stored,
            notice: Notice::default(),
            recipient: Change {
                tenant: scope.tenant(),
                user: Some(scope.user()),
            },
            forwarding: None,
        }
    }

    async fn save(
        &mut self,
        request: &mut LiveRequest<'_, Scope>,
        submitted: [(&'static str, &'static str, Option<String>, String); 3],
        display_currency: Option<String>,
    ) -> Result<(), Error> {
        let mut saved = Vec::new();
        let mut refused: Vec<(&str, PreferenceError)> = Vec::new();
        for (field, kind, value, stored) in submitted {
            let Some(value) = value.filter(|value| *value != stored) else {
                continue;
            };
            match self
                .users
                .save_preference(
                    request.db,
                    request.credential,
                    &request.scope.csrf,
                    kind,
                    &value,
                )
                .await
            {
                Ok(()) => saved.push(field),
                // The session itself is what the host must re-check; anything
                // infrastructural is fatal to the page, as everywhere else.
                Err(PreferenceError::Other(
                    error @ (Error::Unauthorized
                    | Error::Forbidden
                    | Error::Database(_)
                    | Error::Pool(_)
                    | Error::Internal),
                )) => return Err(error),
                Err(error) => refused.push((field, error)),
            }
        }
        if let Some(value) = display_currency
            .map(|value| value.trim().to_owned())
            .filter(|value| *value != self.stored.display_currency)
        {
            let input = if value.is_empty() {
                json!({})
            } else {
                json!({ "code": value })
            };
            let call = Call {
                scope: request.scope,
                credential: request.credential,
                service: "core/user.pages",
                event: "save",
                contract: bilibi_currency::DISPLAY_SET,
            };
            match self.contracts.submit(request.db, &call, input).await {
                Ok(_) => saved.push("Display currency"),
                Err(ContractError::Backend(
                    error @ (Error::Unauthorized
                    | Error::Database(_)
                    | Error::Pool(_)
                    | Error::Internal),
                )) => return Err(error),
                Err(ContractError::Forbidden | ContractError::Backend(Error::Forbidden)) => {
                    if request.scope.impersonator().is_some() {
                        refused.push(("Display currency", PreferenceError::Impersonating));
                    } else {
                        return Err(Error::Forbidden);
                    }
                }
                Err(ContractError::InvalidInput(_)) => {
                    refused.push(("Display currency", PreferenceError::Invalid));
                }
                Err(_) => {
                    refused.push(("Display currency", PreferenceError::Other(Error::Invalid)))
                }
            }
        }
        self.stored = Stored::load(request.db, &self.users, request.scope).await?;
        self.notice = Notice::default();
        if saved.is_empty() && refused.is_empty() {
            return Ok(());
        }
        if refused.is_empty() {
            self.notice.success = true;
            return Ok(());
        }
        let mut notes = Vec::new();
        if !saved.is_empty() {
            notes.push(format!("Saved — {}.", saved.join(", ")));
        }
        let (borrowed, refused): (Vec<_>, Vec<_>) = refused
            .into_iter()
            .partition(|(_, error)| matches!(error, PreferenceError::Impersonating));
        let (invalid, failed): (Vec<_>, Vec<_>) = refused
            .into_iter()
            .partition(|(_, error)| matches!(error, PreferenceError::Invalid));
        let names = |entries: &[(&str, PreferenceError)]| {
            entries
                .iter()
                .map(|(field, _)| *field)
                .collect::<Vec<_>>()
                .join(", ")
        };
        if !borrowed.is_empty() {
            notes.push(format!(
                "Not saved — {}. Appearance settings belong to the account you are viewing.",
                names(&borrowed)
            ));
        }
        if !invalid.is_empty() {
            notes.push(format!(
                "Not saved — {}. Choose a supported value.",
                names(&invalid)
            ));
        }
        if !failed.is_empty() {
            notes.push(format!(
                "Not saved — {}. The change could not be saved.",
                names(&failed)
            ));
        }
        self.notice.error = notes.join(" ");
        Ok(())
    }
}

impl Drop for AppearancePage {
    fn drop(&mut self) {
        if let Some(job) = self.forwarding.take() {
            job.abort();
        }
    }
}

impl LiveState<Scope, Error> for AppearancePage {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        let mut source = self.users.settings.subscribe();
        let (sender, receiver) = tokio::sync::broadcast::channel(16);
        let recipient = self.recipient.clone();
        // The top bar and this page both write theme and time zone display
        // through UserService. A committed setting wakes this account's page;
        // the normal refresh rereads the saved values instead of saving again
        // or keeping a browser-side copy.
        self.forwarding = Some(tokio::spawn(async move {
            loop {
                match source.recv().await {
                    Ok(change)
                        if (change.key == crate::THEME_KEY
                            || change.key == bilibi_datetime::MODE_KEY
                            || change.key == bilibi_locale::LOCALE_KEY
                            || change.key == bilibi_currency::DISPLAY_KEY)
                            && change.scope.kind == bilibi_settings::ScopeKind::User
                            && change.scope.tenant == recipient.tenant
                            && Some(change.scope.id) == recipient.user => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Ok(_) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
                if sender.send(recipient.clone()).is_err() {
                    break;
                }
            }
        }));
        vec![Subscription { receiver }]
    }

    fn update<'a>(&'a mut self, mut request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {
                    self.stored = Stored::load(request.db, &self.users, request.scope).await?;
                }
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    match serde_json::from_value::<Event>(value.clone())
                        .map_err(|_| Error::Invalid)?
                    {
                        Event::Save {
                            theme,
                            locale,
                            timezone_mode,
                            display_currency,
                        } => {
                            let presentation = &self.stored.presentation;
                            let submitted = [
                                ("Theme", "theme", theme, presentation.theme.to_owned()),
                                (
                                    "Time zone display",
                                    "timezone",
                                    timezone_mode,
                                    presentation.mode.as_str().to_owned(),
                                ),
                                (
                                    "Language",
                                    "locale",
                                    locale,
                                    presentation.own_locale.to_owned(),
                                ),
                            ];
                            self.save(&mut request, submitted, display_currency).await?;
                        }
                        Event::ClearFlash { key } => match key.as_str() {
                            "success" => self.notice.success = false,
                            "error" => self.notice.error.clear(),
                            _ => {}
                        },
                    }
                }
            }
            let flash = FlashMap {
                success: if self.notice.success { SAVED } else { "" },
                error: &self.notice.error,
                ..FlashMap::default()
            };
            Ok(LiveBody {
                html: render(&self.stored, flash)?,
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
}
