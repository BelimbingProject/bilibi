//! Accounts panel on a Contact (`person.accounts`). Link and unlink use the
//! same owner as Users, including the browser-only path for the signed-in
//! account. The panel shows the outcome in its own notice because it cannot
//! reach the host page's flash.
use super::{
    event, person_accounts, render, unlinked_accounts, verified_badge, Muted, PersonAccount, Strong,
};
use crate::{
    account_agent::{LINK_SELF, UNLINK_SELF, UPDATE_ACCOUNT},
    contributions::{UPDATE, VIEW},
    web::Pages,
};
use askama::Template;
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_database::Db;
use bilibi_database::{Error, Result};
use bilibi_grid::KeptColumns;
use bilibi_party_ids::PersonId;
use bilibi_security::Scope;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState, PageRequest},
    params, BuiltinColumn, Button, ButtonVariant, Card, Choice, ColumnsOutcome, ConfirmDialog,
    Field, FlexRow, FlexTable, Form, Html, IconButton, IconKind, InputKind, ListColumns, ListSpec,
    ListState, Modal, NoticeKind, PanelNotice, RecordLink, SectionHeading, SortDir, TableEmpty,
};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

/// The panel's order: by name until a heading is pressed.
static SORT: LazyLock<Arc<ListSpec>> = LazyLock::new(|| {
    ListSpec {
        sortable: ["name", "email", "company", "email_verified"]
            .map(|key| (key.into(), SortDir::Asc))
            .into(),
        default_sort: Some("name".into()),
        ..ListSpec::default()
    }
    .shared()
    .expect("person accounts sort")
});

bilibi_table_columns::table_columns! { "core/user",
    static ACCOUNTS = bilibi_table_columns::TableColumns::new("users")
        .viewed_by(&[VIEW, crate::contributions::LIST])
        .shown(&[("organisation_id", "company")])
        .exclude(&[("person_id", "Every row is of the contact this panel is on")]);
}

#[derive(Template)]
#[template(path = "person_accounts.html")]
struct View<'a> {
    id: &'a str,
    notice: Html,
    card: Html,
    dialog: Html,
}
#[derive(Template)]
#[template(path = "person_accounts_card.html")]
struct CardBody {
    heading: Html,
    table: Html,
}

pub(crate) struct PersonAccounts {
    pages: Pages,
    anchor: String,
    person: PersonId,
    framed: bool,
    columns: KeptColumns,
    /// The accounts' order.
    list: ListState,
    rows_changed: bool,
    notice: Option<(NoticeKind, String)>,
    /// Whether the link-account modal is open, with its selected value and refusal.
    linking: bool,
    selected_account: String,
    modal_error: Option<String>,
    /// The listed account an unlink dialog is open for.
    pending_unlink: Option<PersonAccount>,
    listed: Vec<PersonAccount>,
    available: Vec<PersonAccount>,
}
impl PersonAccounts {
    pub fn new(pages: Pages, request: &PageRequest<'_, Scope>) -> Result<Self> {
        let anchor = request.path.get("panel").cloned().ok_or(Error::Invalid)?;
        let person = params::positive_id(request.path.get("id").map(String::as_str))
            .and_then(|id| PersonId::new(id).ok())
            .ok_or(Error::Invalid)?;
        // columns: ACCOUNTS
        let columns = ListColumns::mount(
            "person-accounts-table",
            vec![
                BuiltinColumn::new("name", "Name")
                    .grid_field("users.name")
                    .sortable("name"),
                BuiltinColumn::new("email", "Email")
                    .grid_field("users.email")
                    .sortable("email"),
                BuiltinColumn::new("company", "Desks").sortable("company"),
                BuiltinColumn::new("email_verified", "Email verified")
                    .grid_field("users.email_verified_at")
                    .sortable("email_verified"),
            ],
        )
        .map_err(|_| Error::Internal)?;
        let columns = KeptColumns::later(
            pages.views.clone(),
            "core-user-person-accounts",
            columns,
            &Default::default(),
        );
        Ok(Self {
            pages,
            anchor,
            person,
            framed: request.framed,
            columns,
            list: ListState::parse(&HashMap::new(), SORT.clone()).map_err(|_| Error::Internal)?,
            rows_changed: true,
            notice: None,
            linking: false,
            selected_account: String::new(),
            modal_error: None,
            pending_unlink: None,
            listed: Vec::new(),
            available: Vec::new(),
        })
    }
    fn dom(&self, part: &str) -> String {
        format!("{}-{part}", self.anchor)
    }
    fn arrange(&self, mut users: Vec<PersonAccount>) -> Vec<PersonAccount> {
        match self.list.sort_by.as_deref().unwrap_or("name") {
            "email" => users.sort_by_key(|u| (u.account.email.to_lowercase(), u.account.id)),
            "company" => users.sort_by_key(|u| {
                (
                    u.account
                        .company_name
                        .clone()
                        .unwrap_or_default()
                        .to_lowercase(),
                    u.account.id,
                )
            }),
            "email_verified" => {
                users.sort_by_key(|u| (u.account.email_verified_at.is_none(), u.account.id))
            }
            _ => users.sort_by_key(|u| (u.account.name.to_lowercase(), u.account.id)),
        }
        if self.list.sort_dir == Some(SortDir::Desc) {
            users.reverse();
        }
        users
    }
    fn notice(&mut self, kind: NoticeKind, message: impl Into<String>) {
        self.notice = Some((kind, message.into()));
    }
    async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<LiveBody> {
        self.columns.ready(db, scope).await?;
        self.pages.require(db, scope, VIEW).await?;
        let person = self
            .pages
            .users
            .persons
            .read(db, scope, self.person)
            .await?;
        let can_manage = person.retired_at.is_none()
            && scope.impersonator().is_none()
            && self.pages.allowed(db, scope, UPDATE).await?;
        let can_view_company = self.pages.allowed(db, scope, bilibi_company::VIEW).await?;
        let (accounts, available) = {
            let client = db.get().await?;
            let accounts = person_accounts(&**client, scope, self.person.get()).await?;
            let available = if can_manage {
                unlinked_accounts(&**client, scope).await?
            } else {
                Vec::new()
            };
            (accounts, available)
        };
        if !can_manage {
            self.pending_unlink = None;
            self.linking = false;
            self.modal_error = None;
        }
        let arranged = self.arrange(accounts);
        if self.rows_changed {
            self.columns.load(&arranged, PersonAccount::key);
        }
        self.rows_changed = true;
        let mut rows = Vec::with_capacity(arranged.len());
        for entry in &arranged {
            let user = &entry.account;
            let name = render(&RecordLink {
                workspace: self.framed,
                kind: "core/user",
                record_id: &user.key(),
                href: &format!("/users/{}", user.id),
                class: "font-medium text-ink-strong hover:underline",
                body: Html::text(&user.name),
            })?;
            let company = match (&user.company_name, user.company_id) {
                (Some(company), Some(id)) if can_view_company => render(&RecordLink {
                    workspace: self.framed,
                    kind: "core/company",
                    record_id: &id.to_string(),
                    href: &format!("/companies/{id}"),
                    class: "text-link hover:underline",
                    body: Html::text(company),
                })?,
                (Some(company), _) => render(&Strong { text: company })?,
                (None, _) => render(&Muted { text: "—" })?,
            };
            let mut row = FlexRow::new(user.key())
                .slot("name", name)
                .slot("email", Html::text(&user.email))
                .slot("company", company)
                .slot("email_verified", verified_badge(user)?);
            if can_manage {
                row.actions = render(&IconButton {
                    id: &self.dom(&format!("{}-unlink", user.id)),
                    kind: IconKind::Danger,
                    title: "Unlink this account from the person",
                    event: "request_unlink",
                    name: "id",
                    value: &user.key(),
                    ..IconButton::new("unlink", &format!("Unlink {}", user.name))
                })?;
            }
            rows.push(row);
        }
        ACCOUNTS
            .load(
                db,
                scope,
                &mut self.columns,
                arranged.iter().map(PersonAccount::key),
            )
            .await?;
        let mut table = FlexTable::new("person-accounts-table", self.columns.flex_columns(), rows);
        self.columns.apply_to(&mut table);
        table.sort_by = self.list.sort_by.as_deref();
        table.sort_dir = self.list.sort_dir;
        table.event = "accounts_grid";
        table.target = &self.anchor;
        table.sort_event = "accounts_sort";
        table.sort_target = &self.anchor;
        table.caption = "Accounts of this person";
        table.framed = false;
        table.actions = can_manage;
        if arranged.is_empty() {
            table.empty = Some(TableEmpty::Content(Html::text(
                "No account signs in as this person.",
            )));
        }
        let heading_actions = if can_manage {
            render(&Button {
                id: &self.dom("open-link"),
                button_type: "button",
                event: "open_link_account",
                body: Html::text("Link account"),
                ..Button::default()
            })?
        } else {
            Html::EMPTY
        };
        let heading = render(&SectionHeading {
            id: &self.dom("heading"),
            title: "Accounts",
            count: Some(arranged.len()),
            description: "The accounts this person signs in with.",
            actions: heading_actions,
            ..SectionHeading::default()
        })?;
        let card = render(&Card {
            id: "person-accounts-card",
            inner_class: "p-0",
            role: "region",
            labelledby: &self.dom("heading"),
            body: render(&CardBody {
                heading,
                table: render(&table)?,
            })?,
            ..Card::default()
        })?;
        let notice = match &self.notice {
            Some((kind, message)) => render(&PanelNotice {
                id: &self.dom("notice"),
                kind: *kind,
                dismiss_event: "clear_notice",
                class: "mb-1.5",
                body: Html::text(message),
            })?,
            None => Html::EMPTY,
        };
        let dialog = if let Some(user) = &self.pending_unlink {
            render(&ConfirmDialog {
                id: &self.dom("unlink-confirm"),
                consequence: &format!(
                    "{} will be unlinked from {}.",
                    user.account.name, person.name
                ),
                detail: "The account is signed out, but is not deleted.",
                confirm: "Unlink",
                working: "Unlinking…",
                confirm_event: if user.account.id == scope.user() {
                    UNLINK_SELF
                } else {
                    "unlink"
                },
                cancel_event: "cancel_unlink",
            })?
        } else if self.linking && can_manage {
            self.link_dialog(scope, &available)?
        } else {
            Html::EMPTY
        };
        let rows = arranged.len();
        self.listed = arranged;
        self.available = available;
        Ok(LiveBody {
            html: render(&View {
                id: &self.anchor,
                notice,
                card,
                dialog,
            })?
            .to_string(),
            rows,
            ..LiveBody::default()
        })
    }
    fn listed(&self, value: &serde_json::Value) -> Option<PersonAccount> {
        let id = params::positive_id(value.get("id").and_then(serde_json::Value::as_str))?;
        self.listed.iter().find(|u| u.account.id == id).cloned()
    }
    async fn set_link(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        user: &PersonAccount,
        person: Option<PersonId>,
    ) -> bilibi_agent_api::Result<serde_json::Value> {
        let call = Call {
            scope,
            credential,
            service: "core/user.pages",
            event,
            contract: UPDATE_ACCOUNT,
        };
        self.pages
            .submit_person_link(db, &call, user.account.id, user.version, person)
            .await
    }

    fn link_dialog(&self, scope: &Scope, available: &[PersonAccount]) -> Result<Html> {
        let has_other_accounts = available
            .iter()
            .any(|entry| entry.account.id != scope.user());
        let can_link_self = available
            .iter()
            .any(|entry| entry.account.id == scope.user());
        let select_id = self.dom("link-account");
        let select = Field::in_form("link", "user_id")
            .id(&select_id)
            .kind(InputKind::Select)
            .label("Account")
            .value(self.selected_account.clone())
            .options(
                std::iter::once(Choice::new(
                    if !has_other_accounts {
                        "No unlinked accounts"
                    } else {
                        "Choose an account…"
                    },
                    "",
                ))
                .chain(
                    available
                        .iter()
                        .filter(|u| u.account.id != scope.user())
                        .map(|u| {
                            Choice::new(
                                format!("{} ({})", u.account.name, u.account.email),
                                u.key(),
                            )
                        }),
                )
                .collect(),
            );
        let mut body = Html::EMPTY;
        if let Some(message) = &self.modal_error {
            body.push(&render(&PanelNotice {
                id: &self.dom("link-error"),
                kind: NoticeKind::Error,
                dismiss_event: "clear_link_error",
                class: "mb-2",
                body: Html::text(message),
            })?);
        }
        let mut actions = render(&Button {
            id: &self.dom("link-cancel"),
            button_type: "button",
            event: "close_link_account",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        if can_link_self {
            actions.push(&render(&Button {
                variant: ButtonVariant::Secondary,
                id: &self.dom("link-self"),
                button_type: "button",
                event: LINK_SELF,
                working: "Linking…",
                body: Html::text("Link my account"),
                ..Button::default()
            })?);
        }
        actions.push(&render(&Button {
            variant: ButtonVariant::Primary,
            id: &self.dom("link-submit"),
            button_type: "submit",
            disabled: !has_other_accounts,
            working: "Linking…",
            body: Html::text("Link account"),
            ..Button::default()
        })?);
        body.push(&render(&Form {
            id: &self.dom("link-form"),
            event: "link_account",
            body: render(&select)?,
            actions,
            ..Form::default()
        })?);
        render(&Modal {
            id: &self.dom("link-dialog"),
            title: "Link account",
            description: "The account you choose will sign in as this person.",
            cancel_event: "close_link_account",
            close_icon: true,
            body,
            ..Modal::default()
        })
    }

    fn refusal_message(error: ContractError) -> Result<String> {
        let message: std::borrow::Cow<'static, str> = match error {
            ContractError::Forbidden | ContractError::Backend(Error::Forbidden) => {
                bilibi_ui::forbidden("edit users").into()
            }
            ContractError::InvalidInput(_) => {
                "That account or person is no longer available.".into()
            }
            ContractError::Backend(Error::Conflict | Error::Stale { .. }) => {
                bilibi_ui::stale_record().into()
            }
            ContractError::Backend(Error::Refused(reason)) => return Ok(reason),
            ContractError::Backend(error) => return Err(error),
            _ => "The link could not be changed.".into(),
        };
        Ok(message.into_owned())
    }

    fn refusal(&mut self, error: ContractError) -> Result<()> {
        let message = Self::refusal_message(error)?;
        self.notice(NoticeKind::Error, message);
        Ok(())
    }
    async fn handle(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &serde_json::Value,
    ) -> Result<()> {
        match event(value)? {
            "accounts_sort" => {
                let key = value.get("sort").and_then(serde_json::Value::as_str);
                self.list.next_sort(key.unwrap_or(""));
            }
            "accounts_grid" => {
                let values = params::string_values_checked(value, params::FIELD_LIMIT)
                    .map_err(Error::refused)?;
                let outcome = self
                    .columns
                    .handle_sort(db, scope, &values, &mut self.list)
                    .await;
                self.rows_changed = matches!(outcome, Some(ColumnsOutcome::Sort(_)));
            }
            "clear_notice" => self.notice = None,
            "open_link_account" => {
                self.pending_unlink = None;
                self.linking = true;
                self.selected_account.clear();
                self.modal_error = None;
                self.notice = None;
            }
            "close_link_account" => {
                self.linking = false;
                self.selected_account.clear();
                self.modal_error = None;
            }
            "clear_link_error" => self.modal_error = None,
            action @ ("link_account" | LINK_SELF) => {
                self.notice = None;
                self.modal_error = None;
                let user = if action == LINK_SELF {
                    Some(scope.user())
                } else {
                    self.selected_account =
                        value["link[user_id]"].as_str().unwrap_or("").to_owned();
                    params::positive_id(value["link[user_id]"].as_str())
                        .filter(|user| *user != scope.user())
                };
                let Some(user) =
                    user.and_then(|id| self.available.iter().find(|entry| entry.account.id == id))
                else {
                    let message = "Choose an account that is available to link.";
                    if self.linking {
                        self.modal_error = Some(message.to_owned());
                    } else {
                        self.notice(NoticeKind::Error, message);
                    }
                    return Ok(());
                };
                match self
                    .set_link(db, scope, credential, action, user, Some(self.person))
                    .await
                {
                    Ok(_) => {
                        self.linking = false;
                        self.selected_account.clear();
                        self.modal_error = None;
                        self.notice(NoticeKind::Success, "User link updated.");
                    }
                    Err(error) => {
                        let message = Self::refusal_message(error)?;
                        if self.linking {
                            self.modal_error = Some(message);
                        } else {
                            self.notice(NoticeKind::Error, message);
                        }
                    }
                }
            }
            "request_unlink" => {
                self.notice = None;
                self.linking = false;
                self.modal_error = None;
                match self.listed(value) {
                    Some(user) => self.pending_unlink = Some(user),
                    None => self.notice(NoticeKind::Error, "That account is no longer listed."),
                }
            }
            "cancel_unlink" => self.pending_unlink = None,
            action @ ("unlink" | UNLINK_SELF) => {
                let Some(user) = self.pending_unlink.take() else {
                    return Ok(());
                };
                match self
                    .set_link(db, scope, credential, action, &user, None)
                    .await
                {
                    Ok(_) => self.notice(
                        NoticeKind::Success,
                        format!("{} no longer signs in as this person.", user.account.name),
                    ),
                    Err(error) => self.refusal(error)?,
                }
            }
            _ => return Err(Error::Invalid),
        }
        Ok(())
    }
}
impl LiveState<Scope, Error> for PersonAccounts {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => {
                    self.handle(request.db, request.scope, request.credential, value)
                        .await?
                }
            }
            self.view(request.db, request.scope).await
        })
    }
}
