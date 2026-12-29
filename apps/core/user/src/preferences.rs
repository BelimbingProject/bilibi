//! The signed-in account's appearance (theme, time display, regional locale)
//! and sidebar pins.
//!
//! Every call takes the sealed `Scope` of the session, so a request can never
//! name another account. Theme, time-display mode and locale are Settings
//! values at the account's own scope (`ui.theme`, `ui.timezone.mode`,
//! `ui.locale`); pins are rows of `user_pins` keyed by the current tenant and
//! account IDs. Neither touches account membership.
use crate::pin_reads::{
    list_pins, normalize_label, normalize_url, pin_route_is_portable, pin_route_is_served, Pin,
};
use crate::UserService;
use bilibi_database::Db;
use bilibi_database::{Change, Error, MutationTransaction, Result};
use bilibi_datetime::{Mode, Snapshot};
use bilibi_module_registry::{Contribution, Provenance};
use bilibi_security::Scope;
use bilibi_settings::{Definition, ScopeKind, Setting, Target, Validator, ValueType, DEFINITIONS};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_postgres::GenericClient;

pub const THEME_KEY: &str = "ui.theme";
pub const THEMES: [&str; 3] = ["light", "dark", "system"];
/// Pins per account: storage stays bounded by the account count.
pub const MAX_PINS: i64 = 100;

fn theme_accepts(value: &Value) -> bool {
    value.as_str().is_some_and(|theme| THEMES.contains(&theme))
}
// `system` is the absence of an override, so the stored values are the two
// explicit choices; an editor is not contributed (the appearance page owns it).
inventory::submit! {
    Contribution::new(DEFINITIONS, THEME_KEY,
        Provenance { module: "core/user", source: file!(), line: line!() },
        &Setting::Definition(Definition {
            value_type: ValueType::String,
            scopes: &[ScopeKind::User],
            default: || json!("system"),
            nullable: false, encrypted: false, minimum: None, maximum: None,
            validator: Some(Validator { accepts: theme_accepts, message: "must be light, dark or system" }),
            editor: None,
        }))
}

/// Why an appearance or pin write did not happen, beyond infrastructure
/// failures: a page maps `Invalid` to "Choose a supported value.".
#[derive(Debug, thiserror::Error)]
pub enum PreferenceError {
    #[error("unsupported value")]
    Invalid,
    /// The session is an operator viewing as this account: its appearance
    /// and pins belong to the account, so they are read but never written.
    #[error("impersonating")]
    Impersonating,
    #[error(transparent)]
    Other(#[from] Error),
}
impl From<tokio_postgres::Error> for PreferenceError {
    fn from(error: tokio_postgres::Error) -> Self {
        Error::from(error).into()
    }
}

/// One resolved snapshot for every surface that shows the preferences: the
/// shell's top-bar controls, the appearance page and the preference endpoint.
#[derive(Clone, Debug)]
pub struct Presentation {
    pub theme: &'static str,
    pub mode: Mode,
    pub timezone: String,
    pub locale: &'static str,
    pub language: &'static str,
    /// The account's own locale choice; empty follows the installation.
    pub own_locale: &'static str,
    /// The shell saves `local` time display if this browser reports a zone.
    /// True only while the person has no stored mode.
    pub capture_timezone: bool,
}

/// One appearance write for the signed-in account. Omitted fields stay as
/// they are. `system` removes a saved theme, and an empty locale follows the
/// installation.
pub(crate) struct AppearanceDraft<'a> {
    pub theme: Option<&'a str>,
    pub timezone: Option<&'a str>,
    pub locale: Option<&'a str>,
}

pub(crate) fn appearance_supported(draft: &AppearanceDraft<'_>) -> bool {
    draft.theme.is_none_or(|value| THEMES.contains(&value))
        && draft
            .timezone
            .is_none_or(|value| Mode::parse(value).is_some())
        && draft
            .locale
            .is_none_or(|value| value.is_empty() || bilibi_locale::supports(value))
}

/// The account's resolved theme, time display and locale from one settings
/// snapshot.
pub async fn presentation(
    service: &UserService,
    client: &(impl GenericClient + Sync),
    scope: &Scope,
) -> Result<Presentation> {
    let Snapshot {
        found,
        mode,
        timezone,
        mode_chosen,
    } = service
        .display
        .snapshot(client, scope, None, &[THEME_KEY, bilibi_locale::LOCALE_KEY])
        .await?;
    let theme = found.get(THEME_KEY).ok_or(Error::Internal)?;
    let theme = match theme.value.as_str() {
        Some("light") if theme.overridden => "light",
        Some("dark") if theme.overridden => "dark",
        _ => "system",
    };
    let stored_locale = found
        .get(bilibi_locale::LOCALE_KEY)
        .ok_or(Error::Internal)?;
    let locale = service
        .locales
        .resolve_row(client, scope, stored_locale)
        .await?;
    let own_locale = if stored_locale.overridden { locale } else { "" };
    Ok(Presentation {
        theme,
        mode,
        timezone,
        locale,
        language: bilibi_locale::entry_language(locale),
        own_locale,
        capture_timezone: !mode_chosen && scope.impersonator().is_none(),
    })
}

impl UserService {
    pub async fn presentation(&self, db: &Db, scope: &Scope) -> Result<Presentation> {
        let client = db.get().await?;
        presentation(self, &**client, scope).await
    }

    /// Stores one appearance preference of the signed-in account. `kind` is
    /// `theme`, `timezone` (the time-display mode) or `locale` (empty follows
    /// the installation). An unsupported kind or value is refused, never
    /// guessed.
    pub async fn save_preference(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        kind: &str,
        value: &str,
    ) -> std::result::Result<(), PreferenceError> {
        self.save_preference_mode(db, token, csrf, kind, value, false)
            .await
    }

    /// Saves the browser's `local` time display only while the account has no
    /// stored mode. A person's explicit choice, made before or while this
    /// request runs, always wins. The check and write are atomic.
    pub async fn capture_local_time_display(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
    ) -> std::result::Result<(), PreferenceError> {
        self.save_preference_mode(db, token, csrf, "timezone", "local", true)
            .await
    }

    async fn save_preference_mode(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        kind: &str,
        value: &str,
        only_if_unset: bool,
    ) -> std::result::Result<(), PreferenceError> {
        let client = db.get_mut().await.map_err(Error::from)?;
        let scope = self.sessions.activity(&**client, token).await?;
        if scope.csrf != csrf {
            return Err(Error::Forbidden.into());
        }
        if scope.impersonator().is_some() {
            return Err(PreferenceError::Impersonating);
        }
        match kind {
            "theme" if THEMES.contains(&value) => {
                let mut tx = self
                    .mutations
                    .begin_view_state(
                        &mut *client,
                        scope.mutation_context("user.preference.theme"),
                    )
                    .await?;
                self.apply_appearance(
                    &mut tx,
                    &scope,
                    &AppearanceDraft {
                        theme: Some(value),
                        timezone: None,
                        locale: None,
                    },
                )
                .await?;
                tx.commit().await?;
            }
            "timezone" => {
                let mut tx = self
                    .mutations
                    .begin_view_state(
                        &mut *client,
                        scope.mutation_context("user.preference.timezone"),
                    )
                    .await?;
                if only_if_unset {
                    match self.display.put_mode_if_unset(&mut tx, &scope, value).await {
                        Ok(_) => {}
                        Err(Error::Invalid) => return Err(PreferenceError::Invalid),
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    self.apply_appearance(
                        &mut tx,
                        &scope,
                        &AppearanceDraft {
                            theme: None,
                            timezone: Some(value),
                            locale: None,
                        },
                    )
                    .await?;
                }
                tx.commit().await?;
            }
            "locale" if value.is_empty() || bilibi_locale::supports(value) => {
                let mut tx = self
                    .mutations
                    .begin_view_state(
                        &mut *client,
                        scope.mutation_context("user.preference.locale"),
                    )
                    .await?;
                self.apply_appearance(
                    &mut tx,
                    &scope,
                    &AppearanceDraft {
                        theme: None,
                        timezone: None,
                        locale: Some(value),
                    },
                )
                .await?;
                tx.commit().await?;
            }
            _ => return Err(PreferenceError::Invalid),
        }
        Ok(())
    }

    /// Writes the signed-in account's appearance on the caller's transaction.
    /// The appearance page and `core.user.appearance.set` both use this.
    pub(crate) async fn apply_appearance(
        &self,
        tx: &mut MutationTransaction<'_>,
        scope: &Scope,
        draft: &AppearanceDraft<'_>,
    ) -> std::result::Result<(), PreferenceError> {
        if scope.impersonator().is_some() {
            return Err(PreferenceError::Impersonating);
        }
        if !appearance_supported(draft) {
            return Err(PreferenceError::Invalid);
        }
        let own = Target::User { company: None };
        if let Some(value) = draft.theme {
            if value == "system" {
                self.settings.delete(tx, scope, own, THEME_KEY).await?;
            } else {
                self.settings
                    .put(tx, scope, own, THEME_KEY, json!(value))
                    .await?;
            }
        }
        if let Some(value) = draft.timezone {
            match self.display.put_mode(tx, scope, value).await {
                Ok(_) => {}
                Err(Error::Invalid) => return Err(PreferenceError::Invalid),
                Err(error) => return Err(error.into()),
            }
        }
        if let Some(value) = draft.locale {
            if value.is_empty() {
                self.locales.delete_user(tx, scope).await?;
            } else {
                match self.locales.put_user(tx, scope, value).await {
                    Ok(_) => {}
                    Err(Error::Invalid) => return Err(PreferenceError::Invalid),
                    Err(error) => return Err(error.into()),
                }
            }
        }
        Ok(())
    }
}

// ---- Pins -----------------------------------------------------------------

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PinDraft {
    pub label: String,
    pub url: String,
    pub icon: Option<String>,
}

impl PinDraft {
    pub(crate) fn clean(label: &str, url: &str, icon: Option<&str>) -> Result<Self> {
        let label = normalize_label(label);
        let icon = icon.filter(|icon| !icon.is_empty());
        if url.len() > 8192
            || label.is_empty()
            || label.chars().count() > 150
            || icon
                .is_some_and(|icon| icon.chars().count() > 100 || !bilibi_ui::Icons::is_known(icon))
        {
            return Err(Error::Invalid);
        }
        let url = normalize_url(url)
            .filter(|url| url.len() <= 8192)
            .ok_or(Error::Invalid)?;
        Ok(Self {
            label,
            url,
            icon: icon.map(str::to_owned),
        })
    }
}

impl From<&Pin> for PinDraft {
    fn from(pin: &Pin) -> Self {
        Self {
            label: pin.label.clone(),
            url: pin.url.clone(),
            icon: pin.icon.clone(),
        }
    }
}

/// Every pin writer locks the account before reading the list it will edit.
pub(crate) async fn lock_pins(tx: &MutationTransaction<'_>, scope: &Scope) -> Result<()> {
    if scope.impersonator().is_some() {
        return Err(Error::Forbidden);
    }
    tx.sql()
        .query_one(
            "SELECT id FROM users WHERE tenant_id=$1 AND id=$2 FOR NO KEY UPDATE",
            &[&scope.tenant(), &scope.user()],
        )
        .await?;
    Ok(())
}

pub(crate) async fn apply_pins(
    tx: &mut MutationTransaction<'_>,
    scope: &Scope,
    before: Vec<Pin>,
    after: Vec<PinDraft>,
) -> Result<()> {
    if after.len() > usize::try_from(MAX_PINS).map_err(|_| Error::Internal)? {
        return Err(Error::Invalid);
    }
    let (tenant, user) = (scope.tenant(), scope.user());
    tx.mutate(move |sql| Box::pin(async move {
        let mut changes = Vec::new();
        for pin in &before {
            if after.iter().any(|next| next.url == pin.url) {
                continue;
            }
            sql.execute("DELETE FROM user_pins WHERE tenant_id=$1 AND user_id=$2 AND id=$3",
                &[&tenant,&user,&pin.id]).await?;
            changes.push(Change { kind:"user_pin".into(), id:pin.id, old:json!(pin), new:Value::Null });
        }
        for (index, next) in after.into_iter().enumerate() {
            let order = i32::try_from(index).map_err(|_| Error::Invalid)?;
            let old = before.iter().find(|pin| pin.url == next.url);
            if old.is_some_and(|pin| pin.sort_order == order && PinDraft::from(pin) == next) {
                continue;
            }
            let id = match old {
                Some(pin) => {
                    sql.execute(
                        "UPDATE user_pins SET label=$4,icon=$5,sort_order=$6,updated_at=now() WHERE tenant_id=$1 AND user_id=$2 AND id=$3",
                        &[&tenant,&user,&pin.id,&next.label,&next.icon,&order],
                    ).await?;
                    pin.id
                }
                None => sql.query_one(
                    "INSERT INTO user_pins(tenant_id,user_id,label,url,url_hash,icon,sort_order) VALUES($1,$2,$3,$4,md5($4),$5,$6) RETURNING id",
                    &[&tenant,&user,&next.label,&next.url,&next.icon,&order],
                ).await?.get(0),
            };
            let new = Pin { id, label: next.label, url: next.url, icon: next.icon, sort_order: order };
            changes.push(Change {kind:"user_pin".into(),id,old:json!(old),new:json!(new)});
        }
        Ok(((), changes))
    })).await
}

fn check_pin_session(scope: &Scope, csrf: &str) -> std::result::Result<(), PreferenceError> {
    if scope.csrf != csrf {
        return Err(Error::Forbidden.into());
    }
    if scope.impersonator().is_some() {
        return Err(PreferenceError::Impersonating);
    }
    Ok(())
}

impl UserService {
    /// Toggle the signed-in account's pin and return whether it is now pinned.
    pub async fn toggle_pin(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        label: &str,
        url: &str,
        icon: Option<&str>,
    ) -> std::result::Result<bool, PreferenceError> {
        let draft = PinDraft::clean(label, url, icon).map_err(|_| PreferenceError::Invalid)?;
        let portable_url = pin_route_is_portable(self.pin_routes(), &draft.url);
        let client = db.get_mut().await.map_err(Error::from)?;
        let scope = self.sessions.activity(&**client, token).await?;
        check_pin_session(&scope, csrf)?;
        let identity = if portable_url {
            self.portable_identity_of(&**client, scope.tenant(), scope.user())
                .await?
        } else {
            None
        };
        let mut tx = self
            .mutations
            .begin_view_state(&mut *client, scope.mutation_context("user.pin.toggle"))
            .await?;
        lock_pins(&tx, &scope).await?;
        let before = list_pins(tx.sql(), &scope).await?;
        let visible = if portable_url {
            self.list_portable_pins(tx.sql(), &scope).await?
        } else {
            before.clone()
        };
        let mut after: Vec<_> = before.iter().map(PinDraft::from).collect();
        let pinned = if visible.iter().any(|pin| pin.url == draft.url) {
            if let Some(index) = after.iter().position(|pin| pin.url == draft.url) {
                after.remove(index);
            }
            false
        } else {
            if visible.len() as i64 >= MAX_PINS
                || !pin_route_is_served(self.pin_routes(), &draft.url)
            {
                return Err(PreferenceError::Invalid);
            }
            after.push(draft.clone());
            true
        };
        // The pin may be held only in another tenant: `mutate` refuses a write
        // that changes nothing, so leave this tenant's list alone.
        if pinned || before.iter().any(|pin| pin.url == draft.url) {
            apply_pins(&mut tx, &scope, before, after).await?;
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        if !pinned {
            if let Some(identity) = identity {
                let members = self.identity_memberships(&**client, identity).await?;
                for (other_tenant, other_user) in members {
                    if other_tenant == scope.tenant() && other_user == scope.user() {
                        continue;
                    }
                    let mut other_tx = self
                        .mutations
                        .begin_view_state(
                            &mut *client,
                            bilibi_database::Context::system(
                                other_tenant,
                                "core/user.pins",
                                "user.pin.toggle",
                            ),
                        )
                        .await?;
                    let held = other_tx
                        .sql()
                        .query_opt(
                            "SELECT id FROM user_pins WHERE tenant_id=$1 AND user_id=$2 AND url=$3 FOR UPDATE",
                            &[&other_tenant, &other_user, &draft.url],
                        )
                        .await
                        .map_err(Error::from)?
                        .is_some();
                    if !held {
                        other_tx.rollback().await?;
                        continue;
                    }
                    let target_url = draft.url.clone();
                    other_tx
                        .mutate(move |sql| {
                            Box::pin(async move {
                                let deleted = sql
                                    .query(
                                        "DELETE FROM user_pins WHERE tenant_id=$1 AND user_id=$2 AND url=$3 RETURNING id,label,url,icon,sort_order",
                                        &[&other_tenant, &other_user, &target_url],
                                    )
                                    .await?;
                                let changes = deleted
                                    .into_iter()
                                    .map(|row| {
                                        let pin = Pin {
                                            id: row.get(0),
                                            label: row.get(1),
                                            url: row.get(2),
                                            icon: row.get(3),
                                            sort_order: row.get(4),
                                        };
                                        Change {
                                            kind: "user_pin".into(),
                                            id: pin.id,
                                            old: json!(pin),
                                            new: Value::Null,
                                        }
                                    })
                                    .collect();
                                Ok(((), changes))
                            })
                        })
                        .await?;
                    other_tx.commit().await?;
                }
            }
        }
        Ok(pinned)
    }

    /// Apply the account's requested order. Unlisted pins keep their relative order.
    pub async fn reorder_pins(
        &self,
        db: &mut Db,
        token: &str,
        csrf: &str,
        ordered: &[i64],
    ) -> std::result::Result<(), PreferenceError> {
        if ordered.len() as i64 > MAX_PINS {
            return Err(PreferenceError::Invalid);
        }
        let client = db.get_mut().await.map_err(Error::from)?;
        let scope = self.sessions.activity(&**client, token).await?;
        check_pin_session(&scope, csrf)?;
        let mut tx = self
            .mutations
            .begin_view_state(&mut *client, scope.mutation_context("user.pin.reorder"))
            .await?;
        lock_pins(&tx, &scope).await?;
        let before = list_pins(tx.sql(), &scope).await?;
        let visible = self.list_portable_pins(tx.sql(), &scope).await?;
        let mut seen = std::collections::HashSet::new();
        let after = ordered
            .iter()
            .filter_map(|id| visible.iter().find(|pin| pin.id == *id))
            .chain(before.iter())
            .filter(|pin| seen.insert(pin.url.clone()))
            .map(PinDraft::from)
            .collect();
        apply_pins(&mut tx, &scope, before, after).await?;
        tx.commit().await?;
        Ok(())
    }
}
