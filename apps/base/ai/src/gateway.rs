//! `availability` and `generate`: the switches, the provider, the deadline,
//! the OpenAI-compatible request and the one interaction row. A call holds
//! no connection while the provider works: settings are read on the
//! caller's unit, which releases its connection before the request,
//! Integration records the exchange on its own, and the row is written on
//! the unit's next connection afterwards (ADR 38).
use crate::{
    contributions::{
        AUTOMATION_ENABLED, COMPANY_ENABLED, DOMAIN_ENABLED, ENABLED, GATEWAY_PRINCIPAL, PROVIDERS,
        PROVIDER_KEYS, SYSTEM_CALLS_MAX, SYSTEM_CALLS_PER_DAY, TIMEOUT_MAX, TIMEOUT_MIN,
        TIMEOUT_SECONDS,
    },
    providers::{self, Provider},
    store, Ai, Answer, Availability, Generated, Reason, Request,
};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_integration::{Call, Failure, Origin, Outgoing};
use bilibi_module_registry::Module;
use bilibi_party_ids::OrganisationId;
use bilibi_settings::Target;
use bilibi_tenancy::{ReadClient, Scope};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

/// The longest instructions one call may carry, in characters.
pub const INSTRUCTIONS_CHARACTERS_MAX: usize = 20_000;
/// The longest text one call may carry, in characters.
pub const TEXT_CHARACTERS_MAX: usize = 200_000;
/// The longest answer passed on, in characters; a longer one is a provider
/// error.
pub const ANSWER_CHARACTERS_MAX: usize = 200_000;
/// How long past the deadline the gateway waits for a call that ignores it
/// before cutting it off.
pub const CUT_OFF_GRACE: Duration = Duration::from_secs(2);
/// The largest reply body read from a provider.
const REPLY_BYTES_MAX: u64 = 4 << 20;

/// The default recipient a person can choose. Keep the revision with the
/// action as rendered. It identifies the configuration, not permission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Destination {
    pub provider: String,
    pub revision: String,
}

impl Provider {
    // A name can be reused for a different server. Keep the address out of
    // the page and operation payload, and bind all routing choices together.
    fn revision(&self) -> String {
        use sha2::{Digest, Sha256};
        let routing = json!([self.name, self.base_url, self.model, self.local]);
        data_encoding::HEXLOWER.encode(&Sha256::digest(routing.to_string()))
    }
}

/// What the settings and budget allow, before any call.
enum Configured {
    Ready {
        provider: Provider,
        timeout: Duration,
        system_budget: Option<i64>,
    },
    Unavailable(Reason),
}

/// The bounds on a call; a call outside them is the caller's mistake, never
/// an unavailable model.
fn check(request: &Request<'_>) -> Result<()> {
    let registered = inventory::iter::<Module>
        .into_iter()
        .any(|module| module.id == request.module);
    let instructions = request.instructions.chars().count();
    if !registered
        || request.instructions.trim().is_empty()
        || instructions > INSTRUCTIONS_CHARACTERS_MAX
        || request.text.chars().count() > TEXT_CHARACTERS_MAX
        || request.provider.is_some_and(|name| !providers::name(name))
        || request.deadline.is_zero()
    {
        return Err(Error::Invalid);
    }
    Ok(())
}

fn interaction_id() -> String {
    format!(
        "ai_{}",
        data_encoding::BASE32_NOPAD.encode(uuid::Uuid::new_v4().as_bytes())
    )
}

/// The first choice's message text of a chat-completions reply, if it is a
/// non-empty string within [`ANSWER_CHARACTERS_MAX`].
fn answer_text(reply: &Value) -> Option<String> {
    let text = reply
        .get("choices")?
        .get(0)?
        .get("message")?
        .get("content")?
        .as_str()?;
    (!text.trim().is_empty() && text.chars().count() <= ANSWER_CHARACTERS_MAX)
        .then(|| text.to_owned())
}

impl Ai {
    async fn configured(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        requested: Option<&str>,
        company: Option<OrganisationId>,
    ) -> Result<Configured> {
        let (target, switch, is_system, check_company) = match scope.principal() {
            Some("watchers") => (
                company.map_or(Target::Tenant, Target::Company),
                AUTOMATION_ENABLED,
                true,
                company.is_some(),
            ),
            Some(principal) if self.system_callers.contains_key(principal) => (
                company.map_or(Target::Tenant, Target::Company),
                DOMAIN_ENABLED,
                true,
                company.is_some(),
            ),
            Some(_) => return Ok(Configured::Unavailable(Reason::Disabled)),
            None => {
                let Some(desk) = scope.current_company() else {
                    return Ok(Configured::Unavailable(Reason::Disabled));
                };
                if company.is_some_and(|requested_company| requested_company != desk) {
                    return Ok(Configured::Unavailable(Reason::Disabled));
                }
                (Target::Company(desk), COMPANY_ENABLED, false, false)
            }
        };
        let mut keys = vec![ENABLED, switch, PROVIDERS, TIMEOUT_SECONDS];
        if check_company {
            keys.push(COMPANY_ENABLED);
        }
        if is_system {
            keys.push(SYSTEM_CALLS_PER_DAY);
        }
        let values = self
            .settings
            .resolve_many(client, scope, target, &keys)
            .await?;
        let read = |key: &str| values.get(key).map(|resolved| &resolved.value);
        let on = |key: &str| read(key).and_then(Value::as_bool) == Some(true);
        if !on(ENABLED) || !on(switch) || (check_company && !on(COMPANY_ENABLED)) {
            return Ok(Configured::Unavailable(Reason::Disabled));
        }
        let listed = read(PROVIDERS)
            .and_then(providers::parse)
            .ok_or(Error::Internal)?;
        let chosen = match requested {
            Some(name) => listed.into_iter().find(|provider| provider.name == name),
            None => listed.into_iter().next(),
        };
        let Some(provider) = chosen else {
            return Ok(Configured::Unavailable(Reason::NotConfigured));
        };
        let seconds = read(TIMEOUT_SECONDS)
            .and_then(Value::as_i64)
            .filter(|seconds| (TIMEOUT_MIN..=TIMEOUT_MAX).contains(seconds))
            .ok_or(Error::Internal)?;
        let system_budget = if is_system {
            let limit = read(SYSTEM_CALLS_PER_DAY)
                .and_then(Value::as_i64)
                .filter(|limit| (0..=SYSTEM_CALLS_MAX).contains(limit))
                .ok_or(Error::Internal)?;
            if limit == 0 || store::system_budget_used(client, scope.tenant()).await? >= limit {
                return Ok(Configured::Unavailable(Reason::BudgetExhausted));
            }
            Some(limit)
        } else {
            None
        };
        Ok(Configured::Ready {
            provider,
            timeout: Duration::from_secs(seconds as u64),
            system_budget,
        })
    }

    /// Whether a call to `provider` (or the default) can be made for this
    /// scope now, from settings and current budget alone: no model call, no
    /// key read and no write. When a system principal handles one company's
    /// records, pass `company` so its `ai.company_enabled` switch is checked.
    /// It answers only `Disabled`, `NotConfigured` or `BudgetExhausted` when it
    /// cannot, so a page or caller can skip or hide an AI action. Reads on the
    /// handed client.
    pub async fn availability(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
        provider: Option<&str>,
        company: Option<OrganisationId>,
    ) -> Result<Availability> {
        if provider.is_some_and(|name| !providers::name(name)) {
            return Err(Error::Invalid);
        }
        Ok(
            match self.configured(client, scope, provider, company).await? {
                Configured::Ready { provider, .. } => Availability::Available {
                    provider: provider.name,
                    model: provider.model,
                },
                Configured::Unavailable(reason) => Availability::Unavailable(reason),
            },
        )
    }

    /// The current default for a person's explicit action. Like availability,
    /// this reads no key, logs no interaction and sends nothing.
    pub async fn default_destination(
        &self,
        client: &dyn ReadClient,
        scope: &Scope,
    ) -> Result<Option<Destination>> {
        if scope.principal().is_some() {
            return Ok(None);
        }
        Ok(match self.configured(client, scope, None, None).await? {
            Configured::Ready { provider, .. } => Some(Destination {
                revision: provider.revision(),
                provider: provider.name,
            }),
            Configured::Unavailable(_) => None,
        })
    }

    /// Send only to the default the person saw. Pass the revision returned
    /// by [Self::default_destination] and leave the request provider unset.
    /// A changed destination answers NotConfigured before any disclosure.
    pub async fn generate_at(
        &self,
        db: &mut Db,
        scope: &Scope,
        request: Request<'_>,
        revision: &str,
    ) -> Result<Answer> {
        if scope.principal().is_some() || request.provider.is_some() {
            return Err(Error::Invalid);
        }
        self.dispatch(db, scope, request, Some(revision)).await
    }

    /// One call, on the caller's unit of work. Never call it inside a
    /// transaction: it releases the unit's connection while the model works.
    ///
    /// A switch that is off, a missing provider or an exhausted system budget
    /// answers `Unavailable` at once, with no model call. Otherwise it sends one
    /// chat-completions request through Integration with the deadline (the
    /// smaller of the request's and `ai.timeout_seconds`) and cuts the call off
    /// two seconds after it. Every call that passes the checks writes exactly
    /// one metadata row. `Err` is an invalid request (an unregistered module,
    /// an empty or oversized instruction or text, a malformed provider name, a
    /// zero deadline) or an infrastructure failure, including a row that could
    /// not be written.
    pub async fn generate(
        &self,
        db: &mut Db,
        scope: &Scope,
        request: Request<'_>,
    ) -> Result<Answer> {
        self.dispatch(db, scope, request, None).await
    }

    async fn dispatch(
        &self,
        db: &mut Db,
        scope: &Scope,
        request: Request<'_>,
        expected: Option<&str>,
    ) -> Result<Answer> {
        check(&request)?;
        let started = Instant::now();
        let (configured, key) = {
            let client = db.get().await?;
            let principal_allowed = match scope.principal() {
                None => true,
                Some("watchers") => request.module == "base/watchers",
                Some(principal) => self.system_callers.get(principal) == Some(&request.module),
            };
            let configured = if !principal_allowed {
                Configured::Unavailable(Reason::Disabled)
            } else {
                self.configured(&**client, scope, request.provider, request.company)
                    .await?
            };
            match configured {
                Configured::Ready { ref provider, .. }
                    if expected.is_some_and(|revision| revision != provider.revision()) =>
                {
                    (Configured::Unavailable(Reason::NotConfigured), None)
                }
                Configured::Ready {
                    provider,
                    timeout,
                    system_budget,
                } => {
                    let key_scope = if scope.principal().is_some() {
                        match self
                            .authentication
                            .for_principal(&**client, scope.tenant(), GATEWAY_PRINCIPAL)
                            .await
                        {
                            Ok(gateway) => Ok(Some(gateway)),
                            Err(Error::Forbidden) => Err(Reason::Disabled),
                            Err(error) => return Err(error),
                        }
                    } else {
                        Ok(None)
                    };
                    match key_scope {
                        Err(reason) => (Configured::Unavailable(reason), None),
                        Ok(key_scope) => match self
                            .settings
                            .get(
                                &**client,
                                key_scope.as_ref().unwrap_or(scope),
                                Target::Tenant,
                                PROVIDER_KEYS,
                            )
                            .await
                        {
                            Ok(stored) => {
                                let key = providers::keys(&stored.value)
                                    .ok_or(Error::Internal)?
                                    .remove(&provider.name);
                                let admitted = match system_budget {
                                    Some(limit) => {
                                        store::spend_system_budget(&**client, scope.tenant(), limit)
                                            .await?
                                    }
                                    None => true,
                                };
                                if admitted {
                                    (
                                        Configured::Ready {
                                            provider,
                                            timeout,
                                            system_budget,
                                        },
                                        key,
                                    )
                                } else {
                                    (Configured::Unavailable(Reason::BudgetExhausted), None)
                                }
                            }
                            Err(Error::Forbidden) => {
                                (Configured::Unavailable(Reason::Disabled), None)
                            }
                            Err(error) => return Err(error),
                        },
                    }
                }
                Configured::Unavailable(reason) => (Configured::Unavailable(reason), None),
            }
        };
        let id = interaction_id();
        let input_characters = request.instructions.chars().count() + request.text.chars().count();
        let (provider, timeout) = match configured {
            Configured::Ready {
                provider, timeout, ..
            } => (provider, timeout),
            Configured::Unavailable(reason) => {
                store::record(
                    db,
                    store::Record {
                        public_id: &id,
                        scope,
                        company: request.company,
                        module: request.module,
                        provider: request.provider,
                        model: None,
                        input_characters,
                        output_characters: None,
                        reason: Some(reason),
                        duration: started.elapsed(),
                        exchange_id: None,
                    },
                )
                .await?;
                return Ok(Answer::Unavailable { reason });
            }
        };
        let deadline = request.deadline.min(timeout);
        let body = json!({
            "model": provider.model,
            "messages": [
                {"role": "system", "content": request.instructions},
                {"role": "user", "content": request.text},
            ],
            "stream": false,
        });
        // A redirect is returned rather than followed, so the key never
        // goes elsewhere. A hosted provider is public HTTPS: its name is
        // resolved once, a non-public address is refused and the checked
        // addresses are pinned, so a hostname cannot resolve or rebind to an
        // internal service. Only a provider the operator marked `local` may
        // reach a private address, with the server's own trust store.
        let outgoing = Outgoing::post(provider.endpoint())
            .json(body)
            .timeout(deadline)
            .max_body_bytes(REPLY_BYTES_MAX)
            .no_redirects();
        let mut outgoing = if provider.local {
            outgoing.trust_system_roots()
        } else {
            outgoing.public_https()
        };
        if let Some(key) = &key {
            outgoing = outgoing.header("Authorization", format!("Bearer {key}"));
        }
        let call = Call {
            system: "ai".into(),
            operation: "chat.completions".into(),
            provider: Some(provider.name.clone()),
            correlation_id: Some(id.clone()),
            ..Call::default()
        };
        // The model may take its whole deadline: the unit's connection goes
        // back to the pool meanwhile (ADR 38).
        db.release();
        let sent = tokio::time::timeout(
            deadline + CUT_OFF_GRACE,
            self.integration.send(Origin::User(scope), &call, outgoing),
        )
        .await;
        let (outcome, exchange_id) = match sent {
            Err(_) => (Err(Reason::Timeout), None),
            Ok(Err(Failure::Transport {
                class: "timeout",
                exchange_id,
                ..
            })) => (Err(Reason::Timeout), Some(exchange_id)),
            Ok(Err(Failure::Transport { exchange_id, .. })) => {
                (Err(Reason::ProviderError), Some(exchange_id))
            }
            Ok(Err(Failure::Invalid | Failure::Unrecorded)) => (Err(Reason::ProviderError), None),
            Ok(Ok(reply)) => {
                let text = (200..300)
                    .contains(&reply.status)
                    .then(|| reply.json())
                    .flatten()
                    .as_ref()
                    .and_then(answer_text);
                (text.ok_or(Reason::ProviderError), Some(reply.exchange_id))
            }
        };
        store::record(
            db,
            store::Record {
                public_id: &id,
                scope,
                company: request.company,
                module: request.module,
                provider: Some(&provider.name),
                model: Some(&provider.model),
                input_characters,
                output_characters: outcome.as_ref().ok().map(|text| text.chars().count()),
                reason: outcome.as_ref().err().copied(),
                duration: started.elapsed(),
                exchange_id: exchange_id.as_deref(),
            },
        )
        .await?;
        Ok(match outcome {
            Ok(text) => Answer::Generated(Generated {
                text,
                provider: provider.name,
                model: provider.model,
                interaction_id: id,
            }),
            Err(reason) => Answer::Unavailable { reason },
        })
    }
}
