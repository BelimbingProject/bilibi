//! Delivery channels: where a person can have their notifications sent as well
//! as the bell. A module (Core User's email, an Extension's messaging app)
//! registers one [`Channel`] in a service factory; the person turns it on for
//! themselves, and the notification sink's owner queues, retries and stops
//! each delivery. A channel only says where it would reach someone and hands
//! one message over.
use bilibi_database::{Db, Result};
use bilibi_security::Scope;
use std::{future::Future, pin::Pin};
use tokio_postgres::Client;

/// The key of the email channel. A [`crate::Notice`] whose owner sends its own
/// email names it in `Notice::settled`, so nobody gets two emails.
pub const EMAIL: &str = "email";

/// Whom a channel is asked about.
#[derive(Clone, Copy)]
pub struct Recipient<'a> {
    scope: &'a Scope,
    user: i64,
}
impl<'a> Recipient<'a> {
    /// The signed-in person, choosing for themselves.
    pub fn own(scope: &'a Scope) -> Self {
        Self {
            scope,
            user: scope.user(),
        }
    }
    /// `user` of the tenant in `scope`, which is the delivery principal's.
    pub fn delivery(scope: &'a Scope, user: i64) -> Self {
        Self { scope, user }
    }
    /// Who reads: the person themselves in [`Channel::reach`], the delivery
    /// principal in [`Channel::send`]. Read settings and call out with it.
    pub fn scope(&self) -> &'a Scope {
        self.scope
    }
    pub fn tenant(&self) -> i64 {
        self.scope.tenant()
    }
    /// The account the message is for.
    pub fn user(&self) -> i64 {
        self.user
    }
}

/// All a channel receives. The notification's body stays in Bilibi: the
/// person reads it there, signed in.
#[derive(Clone, Debug)]
pub struct Alert {
    pub title: String,
    /// The full address of the notification's page.
    pub link: String,
    /// The same on every attempt of one delivery. Pass it to a service that
    /// drops repeats: a delivery can be tried again after it arrived.
    pub key: String,
}

/// Whether a channel can reach a person now.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reach {
    /// `address` is how the person knows it: an email address, a number, a
    /// username. Only that person is shown it.
    Ready { address: String },
    /// The person must connect something first, on the local page `url`.
    /// `label` is the button's text and names the app: "Connect Telegram".
    SetUp { label: String, url: String },
    /// Nothing the person can do. `reason` says why and who can help.
    Unavailable { reason: String },
}

/// How one attempt ended. A code is a short lower-case word with underscores;
/// it is shown to operators, so it names no person and no secret.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Delivery {
    Delivered,
    /// The service was unreachable, busy or limiting: try again later.
    Retry(&'static str),
    /// Trying again cannot help: the person blocked the sender or the address
    /// is gone. The person's settings page says the last one was not delivered.
    Refused(&'static str),
}

pub type ReachFuture<'a> = Pin<Box<dyn Future<Output = Result<Reach>> + Send + 'a>>;
pub type DeliveryFuture<'a> = Pin<Box<dyn Future<Output = Delivery> + Send + 'a>>;

/// One way to reach a person outside Bilibi.
pub trait Channel: Send + Sync {
    /// Stable and unique, such as `email`: lower-case letters, digits, `-` and
    /// `_`, starting with a letter. People's choices are kept under it, so a
    /// module that is taken out and put back finds them again.
    fn key(&self) -> &str;
    /// The name people read, such as "Email".
    fn label(&self) -> &str;
    /// Where this would reach `recipient`. Reads the database only, on the
    /// caller's connection: a page asks this each time it is drawn.
    fn reach<'a>(&'a self, client: &'a Client, recipient: Recipient<'a>) -> ReachFuture<'a>;
    /// Hand over one message, in a background job. Call `db.release()` before
    /// talking to a service outside. The caller stops an attempt after a minute.
    fn send<'a>(
        &'a self,
        db: &'a mut Db,
        recipient: Recipient<'a>,
        alert: &'a Alert,
    ) -> DeliveryFuture<'a>;
}

/// A key a channel may have.
pub fn channel_key(key: &str) -> bool {
    key.len() <= 64
        && key.starts_with(|first: char| first.is_ascii_lowercase())
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}
