use super::{call, render, Pages};
use crate::{facade::Currency, DISPLAY_KEY, DISPLAY_SET};
use askama::Template;
use bilibi_agent_api::Error as ContractError;
use bilibi_database::{Db, Error, Result};
use bilibi_settings::ScopeKind;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    page::{
        Change, LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageRequest, Subscription,
    },
    Card, Form, Html, NoticeKind, PanelNotice,
};
use serde_json::{json, Value};

const SAVED: &str = "Display currency saved.";
const IMPERSONATING: &str =
    "Not saved — Display currency. Appearance settings belong to the account you are viewing.";
const INVALID: &str = "Not saved — Display currency. Choose a supported value.";
const FAILED: &str = "Not saved — Display currency. The change could not be saved.";

#[derive(Template)]
#[template(
    source = r#"<div id="{{ id }}" data-target="{{ id }}">{{ card }}</div>"#,
    ext = "html"
)]
struct View<'a> {
    id: &'a str,
    card: Html,
}

struct DisplayCurrencyPanel {
    pages: Pages,
    id: String,
    stored_code: String,
    currencies: Vec<Currency>,
    loaded: bool,
    notice: Option<(NoticeKind, String)>,
    recipient: Change,
    forwarding: Option<tokio::task::JoinHandle<()>>,
}

pub(super) fn mount(
    pages: Pages,
    request: &PageRequest<'_, Scope>,
) -> Result<Box<dyn LiveState<Scope, Error>>> {
    let scope = request.scope.ok_or(Error::Unauthorized)?;
    let id = request
        .path
        .get("panel")
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        })
        .ok_or(Error::Invalid)?
        .clone();
    if request.path.len() != 1 || !request.query.is_empty() {
        return Err(Error::Invalid);
    }
    Ok(Box::new(DisplayCurrencyPanel {
        pages,
        id,
        stored_code: String::new(),
        currencies: Vec::new(),
        loaded: false,
        notice: None,
        recipient: Change {
            tenant: scope.tenant(),
            user: Some(scope.user()),
        },
        forwarding: None,
    }))
}

impl Drop for DisplayCurrencyPanel {
    fn drop(&mut self) {
        if let Some(job) = self.forwarding.take() {
            job.abort();
        }
    }
}

impl DisplayCurrencyPanel {
    async fn load(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        let client = db.get().await?;
        let display = self
            .pages
            .currencies
            .display_currency(&**client, scope)
            .await?;
        let mut currencies = self.pages.currencies.current(&**client, scope).await?;
        if let Some(selected) = display.as_ref().filter(|currency| currency.withdrawn) {
            currencies.insert(0, selected.clone());
        }
        self.stored_code = display.map_or_else(String::new, |currency| currency.code);
        self.currencies = currencies;
        self.loaded = true;
        Ok(())
    }

    fn html(&self) -> Result<String> {
        let mut body = Html::EMPTY;
        if let Some((kind, message)) = &self.notice {
            body.push(&render(PanelNotice {
                id: &format!("{}-notice", self.id),
                kind: *kind,
                dismiss_event: "dismiss_display_notice",
                class: "mb-2",
                body: Html::text(message),
            })?);
        }
        let combobox = render(
            crate::CurrencyField::choices(&self.currencies)
                .in_form(
                    "appearance-display-currency",
                    "display_currency",
                    "Display currency",
                )
                .value(&self.stored_code)
                .placeholder("Choose a currency")
                .hint("Show converted amounts beside each record currency, or leave empty.")
                .wrapper_class("mb-0"),
        )?;
        body.push(&render(Form {
            id: &format!("{}-form", self.id),
            event: "save_display_currency",
            change: true,
            class: "",
            body: combobox,
            actions: Html::EMPTY,
        })?);
        let card = render(Card {
            id: &format!("{}-card", self.id),
            body,
            ..Card::default()
        })?;
        View { id: &self.id, card }
            .render()
            .map_err(|_| Error::Internal)
    }
}

impl LiveState<Scope, Error> for DisplayCurrencyPanel {
    fn subscriptions(&mut self) -> Vec<Subscription> {
        let mut source = self.pages.settings.subscribe();
        let (sender, receiver) = tokio::sync::broadcast::channel(16);
        let recipient = self.recipient.clone();
        self.forwarding = Some(tokio::spawn(async move {
            loop {
                match source.recv().await {
                    Ok(change)
                        if change.key == DISPLAY_KEY
                            && change.scope.kind == ScopeKind::User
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

    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut announced = None;
            match request.input {
                LiveInput::Refresh => {
                    self.load(request.db, request.scope).await?;
                }
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => match value.get("type").and_then(Value::as_str) {
                    Some("save_display_currency") => {
                        let submitted = value
                            .get("display_currency")
                            .and_then(Value::as_str)
                            .ok_or(Error::Invalid)?
                            .trim()
                            .to_owned();
                        if !self.loaded || submitted != self.stored_code {
                            let input = if submitted.is_empty() {
                                json!({})
                            } else {
                                json!({ "code": submitted })
                            };
                            let result = self
                                .pages
                                .contracts
                                .submit(
                                    request.db,
                                    &call(
                                        request.scope,
                                        request.credential,
                                        "save_display_currency",
                                        DISPLAY_SET,
                                    ),
                                    input,
                                )
                                .await;
                            let next = match result {
                                Ok(_) => (NoticeKind::Success, SAVED.to_owned()),
                                Err(ContractError::Backend(
                                    error @ (Error::Unauthorized
                                    | Error::StepUpRequired { .. }
                                    | Error::Database(_)
                                    | Error::Pool(_)
                                    | Error::Internal),
                                )) => return Err(error),
                                Err(
                                    ContractError::Forbidden
                                    | ContractError::Backend(Error::Forbidden),
                                ) => (
                                    NoticeKind::Error,
                                    if request.scope.impersonator().is_some() {
                                        IMPERSONATING.to_owned()
                                    } else {
                                        bilibi_ui::forbidden("change display currency")
                                    },
                                ),
                                Err(ContractError::InvalidInput(_)) => {
                                    (NoticeKind::Error, INVALID.to_owned())
                                }
                                Err(_) => (NoticeKind::Error, FAILED.to_owned()),
                            };
                            announced = Some((next.0.status(), next.1.clone()));
                            self.notice = Some(next);
                        }
                        self.load(request.db, request.scope).await?;
                    }
                    Some("dismiss_display_notice") => {
                        self.notice = None;
                    }
                    _ => return Err(Error::Invalid),
                },
            }
            Ok(LiveBody {
                html: self.html()?,
                notice: announced,
                rows: 1,
                ..LiveBody::default()
            })
        })
    }
}
