//! `/settings/notifications`: the channels the signed-in person also gets
//! their notifications by. Each switch saves as it changes, through the
//! contract an AI connection uses (`crate::notification_agent`).
use crate::{alerts::Offered, notification_agent::SET_CHANNEL, web::Pages};
use askama::Template;
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_database::{Db, Error, Result};
use bilibi_notifications::Reach;
use bilibi_security::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, Subscription},
    params, Button, Card, Field, FlashGroup, FlashMap, Form, Header, Html, InputKind, SettingsTab,
    StatusKind,
};
use serde_json::{json, Value};

const SAVED: &str = "Notification settings saved.";
const NOT_SAVED: &str = "Your notification settings were not saved. Try again.";
const NOT_DELIVERED: &str = "The last notification did not arrive.";

#[derive(Template)]
#[template(path = "notification_settings.html")]
struct ChannelsView {
    flash: Html,
    header: Html,
    current: SettingsTab,
    show_ownership: bool,
    heading: &'static str,
    body: Html,
}

fn render(fragment: impl Template) -> Result<Html> {
    Html::render(&fragment).map_err(|_| Error::Internal)
}

/// One switch, or the button that connects a channel not connected yet.
fn channel_field(channel: &Offered, impersonated: bool) -> Result<Html> {
    let field = Field::named(format!("channels[{}]", channel.key))
        .id(format!("channel-{}", channel.key))
        .kind(InputKind::Switch)
        .label(channel.label.clone())
        .value(if channel.on { "true" } else { "false" });
    let mut connect = Html::EMPTY;
    let mut field = match &channel.reach {
        Reach::Ready { address } => field.hint(address.clone()),
        Reach::SetUp { label, url } => {
            connect = render(Button {
                id: &format!("connect-{}", channel.key),
                href: url,
                body: Html::text(label),
                ..Button::default()
            })?;
            if !channel.on {
                return Ok(connect);
            }
            // Connected before: it can be connected again or turned off.
            field.hint("Not connected.")
        }
        Reach::Unavailable { reason } if channel.on => field.hint(reason.clone()),
        Reach::Unavailable { reason } => field.hint(reason.clone()).disabled(),
    };
    if channel.on && channel.failed {
        field = field.error(NOT_DELIVERED);
    }
    if impersonated {
        field = field.disabled();
    }
    let mut row = render(field)?;
    row.push(&connect);
    Ok(row)
}

/// Whether the last change was kept; none shows no message.
type Outcome = Option<std::result::Result<(), String>>;

async fn page(db: &mut Db, pages: &Pages, scope: &Scope, outcome: &Outcome) -> Result<String> {
    let client = db.get().await?;
    let offered = pages.users.notification_channels(client, scope).await?;
    let show_ownership = bilibi_tenancy::ownership_visible(&**client, scope).await?;
    let mut fields = Html::EMPTY;
    for channel in &offered {
        fields.push(&channel_field(channel, scope.impersonator().is_some())?);
    }
    let body = render(Card {
        id: "notification-channels",
        title: "Also notify me by",
        body: render(Form {
            id: "notification-channels-form",
            event: "keep_channels",
            change: true,
            class: "",
            body: fields,
            actions: Html::EMPTY,
        })?,
        ..Card::default()
    })?;
    render(ChannelsView {
        flash: render(FlashGroup {
            id: "flash-group",
            flash: match outcome {
                None => FlashMap::default(),
                Some(Ok(())) => FlashMap {
                    success: SAVED,
                    ..FlashMap::default()
                },
                Some(Err(message)) => FlashMap {
                    error: message,
                    ..FlashMap::default()
                },
            },
        })?,
        header: render(Header {
            title: Html::text("My settings"),
            ..Header::default()
        })?,
        current: SettingsTab::Notifications,
        show_ownership,
        heading: "Notifications",
        body,
    })
    .map(|html| html.to_string())
}

pub(crate) struct ChannelsPage {
    pages: Pages,
    outcome: Outcome,
}

impl ChannelsPage {
    pub(crate) fn new(pages: Pages) -> Self {
        Self {
            pages,
            outcome: None,
        }
    }

    /// Keeps each switch that differs from what is stored.
    async fn keep(&mut self, request: &mut LiveRequest<'_, Scope>, value: &Value) -> Result<()> {
        let sent = params::form_values_checked(value, "channels", params::FIELD_LIMIT)
            .map_err(Error::refused)?;
        let client = request.db.get().await?;
        let stored = self
            .pages
            .users
            .notification_channels(client, request.scope)
            .await?;
        for (channel, on) in sent {
            let on = on == "true";
            if !stored
                .iter()
                .any(|known| known.key == channel && known.on != on)
            {
                continue;
            }
            let call = Call {
                scope: request.scope,
                credential: request.credential,
                service: "core/user.pages",
                event: "keep_channels",
                contract: SET_CHANNEL,
            };
            let kept = self
                .pages
                .contracts
                .submit(request.db, &call, json!({"channel": channel, "on": on}))
                .await;
            self.outcome = Some(match kept {
                Ok(_) => Ok(()),
                Err(ContractError::Backend(Error::Unauthorized)) => {
                    return Err(Error::Unauthorized)
                }
                Err(_) => Err(NOT_SAVED.into()),
            });
            if matches!(self.outcome, Some(Err(_))) {
                break;
            }
        }
        Ok(())
    }
}

impl LiveState<Scope, Error> for ChannelsPage {
    fn update<'a>(&'a mut self, mut request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            let mut notice = None;
            match request.input {
                LiveInput::Refresh | LiveInput::Params(_) => {}
                LiveInput::Event(value) => match value.get("type").and_then(Value::as_str) {
                    Some("keep_channels") => {
                        self.outcome = None;
                        self.keep(&mut request, value).await?;
                        notice = match &self.outcome {
                            Some(Ok(())) => Some((StatusKind::Success, SAVED.into())),
                            Some(Err(message)) => Some((StatusKind::Error, message.clone())),
                            None => None,
                        };
                    }
                    Some("clear-flash") => self.outcome = None,
                    _ => return Err(Error::Invalid),
                },
            }
            Ok(LiveBody {
                html: page(request.db, &self.pages, request.scope, &self.outcome).await?,
                notice,
                ..LiveBody::default()
            })
        })
    }
    fn subscriptions(&mut self) -> Vec<Subscription> {
        vec![self.pages.users.notifications.subscribe()]
    }
}
