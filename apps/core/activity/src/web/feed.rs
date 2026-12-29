//! `/settings/calendar-feed`: the signed-in person's calendar feed link
//! (`feed.rs`). They see whether they have one, when it was made and last
//! read; make, replace or revoke it; and see a new link once. An
//! administrator who holds `core.activity.feed.manage` also sees every
//! person's link, as a list with search, sort and pages in the address, and
//! revokes any. Every write calls the operation contract agents use
//! (`core.activity.create_feed_key`, `.revoke_feed_key`).
use super::{event, refusal, render, sentences, BrowserZone, Clock, Pages, Refusal};
use crate::{FeedKeyPage, FeedKeyQuery, FeedKeySort};
use askama::Template;
use bilibi_agent_api::Error as ContractError;
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_tenancy::Scope;
use bilibi_ui::{
    list_state::{InvalidPageSize, FILTERS_FORM},
    page::*,
    params, Alert, Badge, BadgeKind, BuiltinColumn, Button, ButtonVariant, Card, ColumnsOutcome,
    ConfirmDialog, EmptyState, Fact, Facts, FilterToolbar, FlashGroup, FlexRow, FlexTable, Form,
    Header, Html, IconButton, ListColumns, ListSpec, ListState, PageCounts, Pagination, ProofInput,
    SectionHeading, SortDir, StatusKind, TableEmpty, ToolbarControl, NO_FLASH,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, LazyLock},
};

bilibi_table_columns::table_columns! { "core/activity",
    static LINKS = bilibi_table_columns::TableColumns::new("core_activity_feed_keys")
        .key(&["user_id"])
        .shown(&[
            ("user_id", "person"),
            ("created_at", "made"),
            ("last_used_at", "used"),
        ]);
}

/// Everyone's links: newest first, sortable by when each was made or last
/// read, searched by the person's name or account email.
const SIZES: [u64; 3] = [25, 50, 100];
static SPEC: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: BTreeMap::from([
            ("made".into(), SortDir::Desc),
            ("used".into(), SortDir::Desc),
        ]),
        default_sort: Some("made".into()),
        page_sizes: SIZES.to_vec(),
        default_page_size: 25,
        page_size_param: "per_page".into(),
        invalid_page_size: InvalidPageSize::Default,
        omit_blank: vec!["search".into()],
        ..ListSpec::default()
    }
    .shared()
    .expect("feed key list spec")
});

#[derive(Template)]
#[template(path = "feed_settings.html")]
struct View {
    flash: Html,
    header: Html,
    sharing: Html,
    show_ownership: bool,
    reminders: Html,
    own: Html,
    link: Html,
    everyone: Html,
    dialog: Html,
}

/// The link just made, as one copy box (the key is shown only here).
#[derive(Template)]
#[template(
    source = r#"{% import "components.html" as ui %}<div class="ui-surface" data-hook="ClipboardCopy">{% call ui::copy_box(id="feed-link", label="Your calendar feed link", text=link, copy_label="Copy link", secret=true) %}{% endcall %}</div>"#,
    ext = "html"
)]
struct LinkBox<'a> {
    link: &'a str,
}

/// What a confirmation is about.
enum Confirm {
    /// Make a first link: asks for the 2FA code.
    Make,
    Replace,
    Revoke,
    /// An administrator revoking another person's link.
    RevokeUser(i64, String),
}

pub(crate) struct Feed {
    pages: Pages,
    zone: BrowserZone,
    /// Everyone's links: the search, sort and page in the address.
    list: ListState,
    columns: KeptColumns,
    /// The link made by this visit, shown until the page is left.
    link: Option<String>,
    confirm: Option<Confirm>,
    /// What the last attempt with a code said, shown in the dialog.
    code_error: Option<String>,
    flash: Option<(StatusKind, String)>,
}

impl Feed {
    pub fn new(pages: Pages, query: &HashMap<String, String>) -> Result<Self> {
        // columns: LINKS
        let columns = KeptColumns::later(
            pages.views.clone(),
            "core-activity-feed-keys",
            ListColumns::mount(
                "feed-keys",
                vec![
                    BuiltinColumn::new("person", "Person"),
                    BuiltinColumn::new("made", "Made").sortable("made"),
                    BuiltinColumn::new("used", "Last read").sortable("used"),
                ],
            )
            .map_err(|_| Error::Internal)?,
            query,
        );
        Ok(Self {
            pages,
            zone: BrowserZone::new(),
            list: ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?,
            columns,
            link: None,
            confirm: None,
            code_error: None,
            flash: None,
        })
    }

    async fn write(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
    ) -> Result<Option<Value>> {
        let call = self.pages.call(scope, credential, event, contract);
        match self.pages.contracts.submit(db, &call, input).await {
            Ok(result) => Ok(Some(result)),
            Err(error) => {
                let (action, retry) = if contract == crate::diary::SET {
                    (
                        "change diary sharing",
                        "Could not save diary sharing. Try again.",
                    )
                } else {
                    (
                        "change calendar feed links",
                        "The link was not changed. Try again.",
                    )
                };
                let message = match refusal(error, action, retry)? {
                    Refusal::Message(message) => message,
                    Refusal::Fields(fields) => sentences(&fields),
                };
                self.flash = Some((StatusKind::Error, message));
                Ok(None)
            }
        }
    }

    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let name = event(value)?;
        if !matches!(name, "save_diary" | "clear-flash") {
            bilibi_authz::authorize_proof(&**db.get().await?, scope, crate::VIEW).await?;
        }
        match name {
            "browser_timezone" => self.zone.accept(value),
            "make_link" | "replace_link" => {
                let name = if name == "make_link" {
                    "make_link"
                } else {
                    "replace_link"
                };
                if !matches!(
                    (name, &self.confirm),
                    ("make_link", Some(Confirm::Make)) | ("replace_link", Some(Confirm::Replace))
                ) {
                    return Err(Error::Invalid);
                }
                let code = value["code"].as_str().unwrap_or_default().trim().to_owned();
                if code.is_empty() {
                    self.code_error =
                        Some("Enter the 6-digit code from your authenticator app.".into());
                    return Ok(());
                }
                // The operator's fresh code rides on the request, as an
                // agent's `step_up_code` does; the owner spends it inside
                // the commit (`.always()`).
                let presented = scope.clone().presenting_step_up(&code);
                let call = self.pages.call(
                    &presented,
                    credential,
                    name,
                    "core.activity.create_feed_key",
                );
                match self.pages.contracts.submit(db, &call, json!({})).await {
                    Ok(result) => {
                        self.confirm = None;
                        self.code_error = None;
                        if let Some(url) = result["result"]["url"].as_str() {
                            self.link = Some(url.to_owned());
                        }
                        self.flash = Some((
                            StatusKind::Success,
                            "Link made. Copy it now: it is shown only once.".into(),
                        ));
                    }
                    Err(ContractError::Backend(Error::StepUpRequired { reason, operation })) => {
                        self.code_error = Some(match reason {
                            // Enrolment is the host's prompt: it enrols and comes back.
                            "not_enrolled" => {
                                return Err(Error::StepUpRequired { reason, operation })
                            }
                            "invalid_code" => "That code was not accepted. Enter the current code from your authenticator app.",
                            "locked" => "Too many wrong codes. Wait a while, then try again with a fresh code.",
                            "impersonating" => "A link cannot be made while viewing as someone else.",
                            "unavailable" => "No authenticator is set up on this server, so a link cannot be made.",
                            _ => "Enter the current 6-digit code from your authenticator app.",
                        }.into());
                    }
                    Err(error) => {
                        let message = match refusal(
                            error,
                            "change calendar feed links",
                            "The link was not changed. Try again.",
                        )? {
                            Refusal::Message(message) => message,
                            Refusal::Fields(fields) => sentences(&fields),
                        };
                        self.confirm = None;
                        self.flash = Some((StatusKind::Error, message));
                    }
                }
            }
            "request_make" => {
                self.code_error = None;
                self.confirm = Some(Confirm::Make);
            }
            "request_replace" => {
                self.code_error = None;
                self.confirm = Some(Confirm::Replace);
            }
            "request_revoke" => self.confirm = Some(Confirm::Revoke),
            "request_revoke_user" => {
                let user = value["user"]
                    .as_str()
                    .and_then(|v| v.parse::<i64>().ok())
                    .filter(|id| *id > 0)
                    .ok_or(Error::Invalid)?;
                let name = self
                    .pages
                    .names(db, scope, &[user])
                    .await?
                    .remove(&user)
                    .unwrap_or_else(|| format!("Account {user}"));
                self.confirm = Some(Confirm::RevokeUser(user, name));
            }
            "cancel_confirm" => {
                self.confirm = None;
                self.code_error = None;
            }
            "revoke_link" => {
                let Some(confirm) = self.confirm.take() else {
                    return Ok(());
                };
                let (input, own) = match confirm {
                    Confirm::RevokeUser(user, _) if user != scope.user() => {
                        (json!({"user_id": user}), false)
                    }
                    _ => (json!({}), true),
                };
                if self
                    .write(
                        db,
                        scope,
                        credential,
                        "revoke_link",
                        "core.activity.revoke_feed_key",
                        input,
                    )
                    .await?
                    .is_some()
                {
                    if own {
                        self.link = None;
                    }
                    self.flash = Some((
                        StatusKind::Success,
                        "Link revoked. It stopped working at once.".into(),
                    ));
                }
            }
            "filters" => {
                let filters = params::form_values_checked(value, FILTERS_FORM, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                self.list.apply_filters(&filters);
            }
            "clear" => self
                .list
                .apply_filters(&HashMap::from([("search".into(), String::new())])),
            "page" => self
                .list
                .put_page(value.get("page").and_then(Value::as_str)),
            "sort" => {
                self.list.next_sort(value["sort"].as_str().unwrap_or(""));
            }
            "grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                if let ColumnsOutcome::Sort(key) = self.columns.handle(db, scope, &values).await {
                    self.list.next_sort(&key);
                }
            }
            "save_diary" => {
                let form = params::form_values_checked(value, "diary", params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let input = match form.get("level") {
                    Some(level) => json!({"level": level}),
                    None => json!({}),
                };
                if self
                    .write(
                        db,
                        scope,
                        credential,
                        "save_diary",
                        crate::diary::SET,
                        input,
                    )
                    .await?
                    .is_some()
                {
                    self.flash = Some((StatusKind::Success, "Diary sharing saved.".into()));
                }
            }
            "save_reminder_defaults" => {
                self.flash = Some(
                    super::reminder_defaults::save(db, &self.pages, scope, credential, value)
                        .await?,
                );
            }
            "clear-flash" => self.flash = None,
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }

    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.ready(db, scope).await?;
        let can_view =
            match bilibi_authz::authorize_proof(&**db.get().await?, scope, crate::VIEW).await {
                Ok(()) => true,
                Err(Error::Forbidden) => false,
                Err(error) => return Err(error),
            };
        let confirm = self.confirm.as_ref().filter(|_| can_view);
        let proof = match confirm {
            Some(Confirm::Make) => Some((
                "make_link",
                "Make your calendar link",
                "Anyone with this read-only link can see activities you join until you revoke it.",
                "Make link",
            )),
            Some(Confirm::Replace) => Some((
                "replace_link",
                "Replace your calendar link?",
                "The old link stops working at once, and your calendar app needs the new one.",
                "Replace link",
            )),
            _ => None,
        };
        if let Some((event, title, description, submit)) = proof {
            return Ok(LiveBody {
                html: self
                    .code_dialog(scope, event, title, description, submit)
                    .await?
                    .to_string(),
                query: self.columns.query(self.list.to_params()),
                ..LiveBody::default()
            });
        }
        let (reminders, own, link, everyone, administrator) = if can_view {
            let clock = Clock::new(db, &self.pages, scope, self.zone.zone.as_deref()).await?;
            let (everyone, administrator) = match self.everyone(db, scope, &clock).await? {
                Some(everyone) => (everyone, true),
                None => (Html::EMPTY, false),
            };
            (
                super::reminder_defaults::settings(db, &self.pages, scope).await?,
                self.own_link(db, scope, &clock).await?,
                self.new_link()?,
                everyone,
                administrator,
            )
        } else {
            (Html::EMPTY, Html::EMPTY, Html::EMPTY, Html::EMPTY, false)
        };
        let dialog = match self.confirm.as_ref().filter(|_| can_view) {
            None => Html::EMPTY,
            Some(Confirm::Make | Confirm::Replace) => Html::EMPTY,
            Some(Confirm::Revoke) => render(
                ConfirmDialog {
                    id: "feed-confirm",
                    consequence: "Revoke your calendar link?",
                    detail: "It stops working at once. Make a new one any time.",
                    confirm: "Revoke",
                    working: "Revoking…",
                    confirm_event: "revoke_link",
                    cancel_event: "cancel_confirm",
                }
                .destructive(),
            )?,
            Some(Confirm::RevokeUser(_, name)) => render(
                ConfirmDialog {
                    id: "feed-confirm",
                    consequence: &format!("Revoke {name}’s calendar link?"),
                    detail: "It stops working at once. They can make a new one.",
                    confirm: "Revoke",
                    working: "Revoking…",
                    confirm_event: "revoke_link",
                    cancel_event: "cancel_confirm",
                }
                .destructive(),
            )?,
        };
        let mut flash = NO_FLASH;
        if let Some((kind, message)) = &self.flash {
            match kind {
                StatusKind::Success => flash.success = message,
                _ => flash.error = message,
            }
        }
        let show_ownership = {
            let client = db.get().await?;
            bilibi_tenancy::ownership_visible(&**client, scope).await?
        };
        let html = render(View {
            flash: render(FlashGroup {
                id: "feed-flash",
                flash,
            })?,
            header: render(Header {
                title: Html::text("My settings"),
                ..Header::default()
            })?,
            sharing: super::availability::sharing(&self.pages, db, scope).await?,
            show_ownership,
            reminders,
            own,
            link,
            everyone,
            dialog,
        })?;
        let body = if can_view {
            render(super::Region {
                id: "feed-region",
                target: false,
                timezone_request: self.zone.request(),
                body: html,
            })?
        } else {
            html
        };
        Ok(LiveBody {
            html: body.to_string(),
            // The list's search, sort and page belong to the address only
            // for the administrator who sees the list.
            query: if administrator {
                self.columns.query(self.list.to_params())
            } else {
                HashMap::new()
            },
            ..LiveBody::default()
        })
    }

    async fn own_link(&self, db: &Db, scope: &Scope, clock: &Clock) -> Result<Html> {
        let mine = self.pages.activities.feed_key(db, scope).await?;
        let mut actions = Html::EMPTY;
        let facts = vec![
            Fact {
                title: "Link",
                id: "feed-status",
                value: render(match &mine {
                    Some(_) => Badge::status(BadgeKind::Success, "Active"),
                    None => Badge::status(BadgeKind::Neutral, "None"),
                })?,
            },
            Fact {
                title: "Made",
                id: "feed-made",
                value: match &mine {
                    Some(key) => clock.time("feed-made-at", key.created_at)?,
                    None => Html::text("—"),
                },
            },
            Fact {
                title: "Last read",
                id: "feed-used",
                value: match mine.as_ref().and_then(|key| key.last_used_at) {
                    Some(at) => clock.time("feed-used-at", at)?,
                    None => Html::text(if mine.is_some() { "Never" } else { "—" }),
                },
            },
        ];
        if mine.is_some() {
            actions.push(&render(Button {
                id: "feed-replace",
                button_type: "button",
                event: "request_replace",
                body: Html::text("Replace link"),
                ..Button::default()
            })?);
            actions.push(&render(Button {
                id: "feed-revoke",
                button_type: "button",
                event: "request_revoke",
                variant: ButtonVariant::Danger,
                body: Html::text("Revoke link"),
                ..Button::default()
            })?);
        } else {
            actions.push(&render(Button {
                id: "feed-make",
                button_type: "button",
                event: "request_make",
                variant: ButtonVariant::Primary,
                body: Html::text("Make link"),
                ..Button::default()
            })?);
        }
        let mut body = render(SectionHeading {
            id: "feed-own-heading",
            title: "Calendar Feed",
            description: "Subscribe in another calendar app with a read-only link to the activities you can see.",
            ..SectionHeading::default()
        })?;
        body.push(&render(Facts {
            id: "feed-facts",
            items: facts,
        })?);
        body.push(&actions);
        render(Card {
            id: "feed-own",
            body,
            ..Card::default()
        })
    }

    fn new_link(&self) -> Result<Html> {
        match &self.link {
            Some(link) => {
                let mut body = render(SectionHeading {
                    id: "feed-link-heading",
                    title: "Your new link",
                    description:
                        "Paste this into a calendar app to subscribe, as the link is shown once.",
                    ..SectionHeading::default()
                })?;
                body.push(&render(LinkBox { link })?);
                render(Card {
                    id: "feed-link-card",
                    body,
                    ..Card::default()
                })
            }
            None => Ok(Html::EMPTY),
        }
    }

    /// The dialog that asks for the operator's current authenticator code
    /// before a link is made or replaced (`.always()`: every time).
    async fn code_dialog(
        &self,
        scope: &Scope,
        event: &str,
        title: &str,
        description: &str,
        submit: &str,
    ) -> Result<Html> {
        let methods = self
            .pages
            .step_up
            .enrolled_methods(scope)
            .await?
            .into_iter()
            .map(|m| bilibi_ui::ProofMethod::new(m.id, m.label, m.code_length, m.numeric))
            .collect::<Vec<_>>();
        let enrolled = !methods.is_empty();
        let impersonating = scope.impersonator().is_some();
        let setup_href = if enrolled || impersonating {
            String::new()
        } else {
            self.pages
                .step_up
                .prompt(scope, "/settings/calendar-feed")
                .await
                .unwrap_or_default()
        };
        let mut step_up = bilibi_ui::StepUp::new(enrolled, setup_href).impersonating(impersonating);
        step_up.body = match &self.code_error {
            Some(message) => render(bilibi_ui::Alert {
                kind: StatusKind::Error,
                id: "feed-code-error",
                class: "mb-2",
                body: Html::text(message),
            })?,
            None => Html::EMPTY,
        };
        step_up.code = render(ProofInput::new("feed-code", "code", methods))?;
        step_up.actions = render(Button {
            id: "feed-code-submit",
            button_type: "submit",
            variant: ButtonVariant::Primary,
            working: "Working…",
            body: Html::text(submit),
            ..Button::default()
        })?;
        step_up.secondary_actions = render(Button {
            id: "feed-code-cancel",
            button_type: "button",
            event: "cancel_confirm",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        step_up.reason = "to make this link.".into();
        let form = render(Form {
            id: "feed-code-form",
            event,
            change: false,
            body: render(step_up)?,
            actions: Html::EMPTY,
            ..Form::default()
        })?;
        let mut body = Html::text(description);
        body.push(&form);
        render(
            bilibi_ui::StepUpGate::action("Calendar feed", title, body)
                .map_err(|_| Error::Internal)?,
        )
    }

    fn query(&self) -> FeedKeyQuery {
        FeedKeyQuery {
            search: self.list.search.trim().chars().take(200).collect(),
            sort: match self.list.sort_by.as_deref() {
                Some("used") => FeedKeySort::Used,
                _ => FeedKeySort::Made,
            },
            descending: self.list.sort_dir != Some(SortDir::Asc),
            page: self.list.page as i64,
            page_size: self.list.page_size as i64,
        }
    }

    async fn read(&self, db: &Db, scope: &Scope) -> Result<Option<FeedKeyPage>> {
        match self
            .pages
            .activities
            .feed_keys(db, scope, &self.query())
            .await
        {
            Ok(page) => Ok(Some(page)),
            Err(Error::Forbidden) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// One page of the links, or `None` for a reader who may not see them.
    async fn keys(&mut self, db: &Db, scope: &Scope) -> Result<Option<FeedKeyPage>> {
        let Some(page) = self.read(db, scope).await? else {
            return Ok(None);
        };
        let total_pages = (page.total.max(0) as u64).div_ceil(self.list.page_size);
        if self.list.clamp_to_last_page(total_pages, true) {
            return self.read(db, scope).await;
        }
        Ok(Some(page))
    }

    /// Every person's link, for an administrator: a list with search, sort
    /// and pages. `None` for anyone else.
    async fn everyone(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        clock: &Clock,
    ) -> Result<Option<Html>> {
        let Some(page) = self.keys(db, scope).await? else {
            return Ok(None);
        };
        let keys = &page.entries;
        let users: Vec<i64> = keys.iter().map(|key| key.user).collect();
        let names = self.pages.names(db, scope, &users).await?;
        let _ = self.columns.load(keys, |key| key.user.to_string());
        let mut rows = Vec::with_capacity(keys.len());
        for key in keys {
            let id = key.user.to_string();
            let mut row = FlexRow::new(&id).slot(
                "person",
                Html::text(names.get(&key.user).map_or("—", String::as_str)),
            );
            row.cells.insert(
                "made".into(),
                bilibi_ui::flex_table::Cell::instant(clock.instant(key.created_at)),
            );
            row.cells.insert(
                "used".into(),
                match key.last_used_at {
                    Some(at) => bilibi_ui::flex_table::Cell::instant(clock.instant(at)),
                    None => bilibi_ui::flex_table::Cell::text("Never"),
                },
            );
            row.actions.push(&render(IconButton {
                id: &format!("feed-revoke-user-{id}"),
                event: "request_revoke_user",
                name: "user",
                value: &id,
                title: "Revoke link",
                ..IconButton::delete("Revoke link")
            })?);
            row.dom_id = Some(format!("feed-key-{id}"));
            rows.push(row);
        }
        let counts = PageCounts::new(
            self.list.page,
            self.list.page_size,
            page.total.max(0) as u64,
        );
        LINKS
            .load(
                db,
                scope,
                &mut self.columns,
                keys.iter().map(|key| key.user),
            )
            .await?;
        let mut table = FlexTable::new("feed-keys", self.columns.flex_columns(), rows)
            .sorted(self.list.sort_by.as_deref(), self.list.sort_dir)
            .pagination(Pagination::new("feed-keys-pagination", counts, &SIZES));
        table.event = "grid";
        table.sort_event = "sort";
        self.columns.apply_to(&mut table);
        table.caption = "Calendar feed links";
        table.actions = true;
        table.framed = false;
        let searching = !self.list.search.trim().is_empty();
        if keys.is_empty() && searching && !page.unsearchable {
            let clear = render(Button {
                id: "feed-keys-clear",
                button_type: "button",
                event: "clear",
                body: Html::text("Clear search"),
                ..Button::default()
            })?;
            table.empty = Some(TableEmpty::State(
                EmptyState::missing(
                    "No links match",
                    "Nobody with a link has that name or email address.",
                )
                .action(clear),
            ));
        }
        let mut body = render(SectionHeading {
            id: "feed-everyone-heading",
            title: "Everyone's links",
            description:
                "Revoke a link that should no longer work, such as one that was shared by mistake.",
            ..SectionHeading::default()
        })?;
        let form = self.list.filters_form();
        body.push(&render(FilterToolbar::new(
            "feed-keys-filters",
            vec![ToolbarControl::search(
                "feed-keys-search",
                "search",
                "Search links by person",
                &form["search"],
                "Search by name or email...",
            )],
        ))?);
        if page.unsearchable {
            body.push(&render(Alert {
                kind: StatusKind::Warning,
                id: "feed-keys-unsearchable",
                class: "mb-2",
                body: Html::text("Too many people have a link to search them by name here. Clear the search and sort by Made or Last read instead."),
            })?);
        }
        body.push(&render(Card {
            id: "feed-everyone",
            inner_class: "p-0",
            body: render(table)?,
            ..Card::default()
        })?);
        Ok(Some(body))
    }
}

impl LiveState<Scope, Error> for Feed {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(query) => {
                    self.list =
                        ListState::parse(query, SPEC.clone()).map_err(|_| Error::Internal)?;
                    self.columns
                        .reopen(request.db, request.scope, query)
                        .await?;
                }
                LiveInput::Event(value) => {
                    self.handle(request.db, request.scope, request.credential, value)
                        .await?;
                }
            }
            self.view(request.db, request.scope).await
        })
    }
}
