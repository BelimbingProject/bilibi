//! PostgreSQL notifications delivered on a dedicated host connection, with no
//! SQL client exposed to subscribers. PostgreSQL publishes a notice at commit.

use crate::{Error, Result};
use std::{collections::HashMap, future::poll_fn, sync::Mutex, time::Duration};
use tokio::sync::{broadcast, watch};
use tokio_postgres::{AsyncMessage, Config, NoTls};

const RETRY: Duration = Duration::from_secs(5);
const LISTEN_WAIT: Duration = Duration::from_secs(10);
const BACKLOG: usize = 1024;

/// Host-provided service for subscribers to PostgreSQL commit notifications.
pub const NOTIFICATIONS: &str = "bootstrap.database_notifications";

/// Shares one listener per channel within the host process.
pub struct Notifications {
    config: Config,
    relays: Mutex<HashMap<&'static str, Listener>>,
}

#[derive(Clone)]
struct Relay {
    notices: broadcast::Sender<Notice>,
    listening: watch::Sender<bool>,
}

struct Listener {
    relay: Relay,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A notice carries an identity or a hint to refresh the current view.
#[derive(Clone)]
pub enum Notice {
    Payload(String),
    Refresh,
}

pub struct Subscription(broadcast::Receiver<Notice>);

impl Subscription {
    pub async fn next(&mut self) -> Option<Notice> {
        match self.0.recv().await {
            Ok(notice) => Some(notice),
            Err(broadcast::error::RecvError::Lagged(_)) => Some(Notice::Refresh),
            Err(broadcast::error::RecvError::Closed) => None,
        }
    }
}

impl Notifications {
    pub(crate) fn new(config: Config) -> Self {
        Self {
            config,
            relays: Mutex::default(),
        }
    }

    /// Subscribe to a code-declared channel. Once this returns, notices from
    /// subsequent commits can be received. A reconnect asks subscribers to
    /// read again for any commits they could not hear.
    pub async fn subscribe(&self, channel: &'static str) -> Result<Subscription> {
        if channel.is_empty()
            || channel.len() > 63
            || !channel.starts_with(|c: char| c.is_ascii_lowercase())
            || channel
                .bytes()
                .any(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_'))
        {
            return Err(Error::Invalid);
        }
        let (notices, mut listening) = {
            let mut relays = self.relays.lock().map_err(|_| Error::Internal)?;
            let listener = relays.entry(channel).or_insert_with(|| {
                let relay = Relay {
                    notices: broadcast::channel(BACKLOG).0,
                    listening: watch::channel(false).0,
                };
                let task = tokio::spawn(relay.clone().run(self.config.clone(), channel));
                Listener { relay, task }
            });
            (
                listener.relay.notices.subscribe(),
                listener.relay.listening.subscribe(),
            )
        };
        tokio::time::timeout(LISTEN_WAIT, listening.wait_for(|ready| *ready))
            .await
            .map_err(|_| Error::Internal)?
            .map_err(|_| Error::Internal)?;
        Ok(Subscription(notices))
    }
}

impl Relay {
    async fn run(self, config: Config, channel: &'static str) {
        let mut established = false;
        loop {
            let _ = self.read(&config, channel, &mut established).await;
            self.listening.send_replace(false);
            let _ = self.notices.send(Notice::Refresh);
            tokio::time::sleep(RETRY).await;
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "The host keeps a dedicated LISTEN connection and exposes only notifications (ADR 37)."
    )]
    async fn read(
        &self,
        config: &Config,
        channel: &'static str,
        established: &mut bool,
    ) -> Result<()> {
        let (client, mut connection) = config.connect(NoTls).await?;
        // drive the connection while LISTEN is sent, then keep reading it for
        // as long as the server holds it open.
        let query = format!("LISTEN \"{channel}\"");
        let listen = client.batch_execute(&query);
        tokio::pin!(listen);
        let mut starting = true;
        loop {
            tokio::select! {
                biased;
                result = &mut listen, if starting => {
                    result?;
                    if *established {
                        let _ = self.notices.send(Notice::Refresh);
                    }
                    *established = true;
                    self.listening.send_replace(true);
                    starting = false;
                }
                message = poll_fn(|cx| connection.poll_message(cx)) => match message {
                    Some(Ok(AsyncMessage::Notification(notice))) => {
                        let _ = self.notices.send(Notice::Payload(notice.payload().into()));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(error.into()),
                    None => return Ok(()),
                }
            }
        }
    }
}
