//! `/authz/roles/{id}` (`role`, `admin.authz.role.view`): one role, the
//! capabilities it grants and the principals holding it.
//!
//! A custom role reads first and is edited in place by an actor who may
//! change roles (`admin.authz.role.update`): its label and description are
//! inline facts, and "Change permissions" folds the same permission picker as
//! Create role under the capabilities, saved with one step-up check. An actor
//! who may delete roles (`admin.authz.role.delete`) deletes a custom role
//! nobody holds, after a confirmation. Every write goes through the AI Connect
//! contracts (`base.authz_agent.role.update`, `.delete`), so the page and an
//! agent run the same checks. System roles stay read-only.
use crate::{
    roles::{self, RoleDetails},
    roles_web::{copyable, fields, owner_name, permission_options, permission_picker, scope_badge},
    web::{names, person, render, Known, Pages, TextCell},
    PageWriteError, Reach,
};
use askama::Template;
use bilibi_database::{Db, Error, Result};
use bilibi_party_ids::OrganisationId;
use bilibi_principal_directory::{PrincipalKind, PrincipalRef};
use bilibi_step_up::InlinePrompt;
use bilibi_tenancy::{NamedOrganisation, Scope};
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    BackLink, Badge, BadgeKind, Button, ButtonVariant, Card, Choice, CommitStates, CommitStatus,
    ConfirmDialog, Fact, Facts, FlexRow, FlexTable, Fold, Header, Html, IconButton, InlineEdit,
    InlineField, InlineLongText, ListColumns, PageVariant, ProofMethod, SectionHeading, StatusKind,
    StepUpCode, StepUpSlot, TableEmpty,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;

#[derive(Template)]
#[template(
    source = r#"{% if grant_all %}<p id="role-grant-all" class="mt-1 text-xs text-ink-subtle">This role can do everything, including anything added later.</p>{% endif %}{% if !capabilities.is_empty() %}<ul id="role-capabilities" class="mt-2 flex flex-wrap gap-1.5">{% for capability in capabilities %}<li class="min-w-0 max-w-full rounded-md bg-surface-sunken px-2 py-1 text-xs leading-tight"><span class="text-ink">{{ capability.name }}</span>{% if capability.reach != Reach::All %}<span class="ml-1.5 text-ink-subtle">· {{ capability.reach.label() }}</span>{% endif %}<span class="block break-all font-mono text-ink-muted">{{ capability.key }}</span></li>{% endfor %}</ul>{% elif !grant_all %}<p class="ui-inset mt-2 bg-surface px-4 text-center text-sm text-ink-muted">This role grants no permissions.</p>{% endif %}"#,
    ext = "html"
)]
struct CapabilityList<'a> {
    grant_all: bool,
    capabilities: &'a [Chip<'a>],
}

/// One granted capability as its chip shows it: the shared plain name
/// (`Vocabulary::capability_name`, as Automation access and Data Mutations
/// name it), its reach, and the key beneath for an administrator.
struct Chip<'a> {
    name: String,
    key: &'a str,
    reach: Reach,
}

/// The capability chips, then "Change permissions" at the standard gap.
#[derive(Template)]
#[template(
    source = r#"<div class="ui-stack">{{ list }}{{ fold }}</div>"#,
    ext = "html"
)]
struct EditableCapabilities {
    list: Html,
    fold: Html,
}

/// The permission picker of an editable role, under "Change permissions".
#[derive(Template)]
#[template(
    source = r#"<form id="role-permissions-form" data-event="role-permissions-change" data-change data-submit-event="save-role-permissions" class="ui-form"><input type="hidden" name="shown_permissions" value="{{ shown }}">{{ permissions }}{{ step_up }}<div class="flex items-center justify-end gap-3">{{ save }}</div></form>"#,
    ext = "html"
)]
struct PermissionsForm {
    /// [`Draft::shown`], posted back with the ticks.
    shown: String,
    permissions: Html,
    step_up: Html,
    save: Html,
}

/// The directory's reference for a role holder; every holder is a user.
fn user_principal(user: i64) -> Option<PrincipalRef> {
    PrincipalRef::new(PrincipalKind::User, user).ok()
}

/// The role holders the directory should name.
fn principals(users: &[i64]) -> Vec<PrincipalRef> {
    users.iter().copied().filter_map(user_principal).collect()
}

fn section(id: &str, card: &str, title: &str, description: &str, body: Html) -> Result<Html> {
    let mut inner = render(SectionHeading {
        id,
        title,
        description,
        ..SectionHeading::default()
    })?;
    inner.push(&body);
    render(Card {
        id: card,
        class: "ui-before",
        role: "region",
        labelledby: id,
        body: inner,
        ..Card::default()
    })
}

fn render_step_up(prompt: &InlinePrompt, error: &str) -> Result<Html> {
    let slot = match prompt {
        InlinePrompt::Hidden => StepUpSlot::Hidden,
        InlinePrompt::Setup { href } => StepUpSlot::Setup { href: href.clone() },
        InlinePrompt::Unavailable => StepUpSlot::Unavailable,
        InlinePrompt::Code { methods } => StepUpSlot::Code {
            methods: methods
                .iter()
                .map(|method| ProofMethod::new(method.id, method.label, 6, true))
                .collect(),
        },
    };
    slot.render("role-permissions-step-up", error)
        .map_err(|_| Error::Internal)
}

/// The permission picker's ticks while the person changes them.
#[derive(Clone)]
struct Draft {
    /// The ticks the form started from. The picker shows only the permissions
    /// it offers this person, and the role can change while the form is open,
    /// so a save compares the ticks with these, never with the stored set.
    shown: Vec<String>,
    ticked: Vec<String>,
}

impl Draft {
    /// The ticks a permission form posts.
    fn posted(value: &Value) -> Self {
        let shown = value["shown_permissions"].as_str().unwrap_or_default();
        Self {
            shown: shown.split_whitespace().map(str::to_owned).collect(),
            ticked: posted_keys(value),
        }
    }

    /// Drops each permission the form showed and the picker no longer offers,
    /// so it counts as neither ticked nor unticked.
    fn forget_unoffered(&mut self, options: &[Choice]) {
        let gone: Vec<String> = self
            .shown
            .iter()
            .filter(|key| options.iter().all(|option| option.value != **key))
            .cloned()
            .collect();
        self.shown.retain(|key| !gone.contains(key));
        self.ticked.retain(|key| !gone.contains(key));
    }

    /// `stored` with the person's own ticks and unticks, and nothing else,
    /// applied.
    fn applied_to(&self, stored: Vec<String>) -> Vec<String> {
        let mut keys: BTreeSet<String> = stored.into_iter().collect();
        keys.retain(|key| !self.shown.contains(key) || self.ticked.contains(key));
        keys.extend(
            self.ticked
                .iter()
                .filter(|key| !self.shown.contains(key))
                .cloned(),
        );
        keys.into_iter().collect()
    }
}

/// What the reader may do to the role on this render.
struct Allowed {
    copy: bool,
    update: bool,
    delete: bool,
}

/// Mounted detail state; a refresh re-reads the role, so a grant change made
/// elsewhere shows on the next update.
pub(crate) struct RoleShow {
    pub(crate) pages: Pages,
    pub(crate) id: i64,
    pub(crate) columns: ListColumns,
    statuses: CommitStates,
    draft: Option<Draft>,
    step_up_error: String,
    confirming_delete: bool,
}

impl RoleShow {
    pub(crate) fn new(pages: Pages, id: i64, columns: ListColumns) -> Self {
        Self {
            pages,
            id,
            columns,
            statuses: CommitStates::default(),
            draft: None,
            step_up_error: String::new(),
            confirming_delete: false,
        }
    }

    /// The page and the role's name, for the shell's title.
    pub(crate) async fn view(&mut self, db: &mut Db, scope: &Scope) -> Result<(String, String)> {
        let client = db.get().await?;
        let companies = self
            .pages
            .grants
            .visible_companies(&**client, scope)
            .await?;
        // Another tenant's id and a missing id are the same answer.
        let details = roles::get(&**client, scope, &companies, self.id)
            .await?
            .ok_or(Error::NotFound)?;
        let owner = match details
            .role
            .company_id
            .and_then(|id| OrganisationId::new(id).ok())
        {
            Some(id) => {
                self.pages
                    .parties
                    .organisation_name(&**client, scope, id)
                    .await?
            }
            None => None,
        };
        let custom = !details.role.is_system;
        let allowed = Allowed {
            copy: copyable(&details)?
                && crate::decide(&**client, scope, roles::CREATE)
                    .await?
                    .allowed,
            update: custom
                && crate::decide(&**client, scope, roles::UPDATE)
                    .await?
                    .allowed,
            delete: custom
                && crate::decide(&**client, scope, roles::DELETE)
                    .await?
                    .allowed
                && !roles::held(&**client, scope, self.id).await?
                && roles::shared_use(&**client, scope, self.id)
                    .await?
                    .is_none(),
        };
        let permissions = if allowed.update {
            Some(self.permissions(db, scope, &details).await?)
        } else {
            None
        };
        let known = names(
            &self.pages.directory,
            &**client,
            scope,
            &principals(&details.principals),
        )
        .await;
        let role = self.id;
        let holders = details.principals.iter().map(|user| {
            let key = bilibi_table_columns::composite(&[&role, user]);
            (user.to_string(), key)
        });
        crate::web::HOLDERS
            .load_keyed(db, scope, &mut self.columns, holders)
            .await?;
        Ok((
            self.render(&details, owner.as_ref(), &allowed, permissions, &known)?,
            details.role.name,
        ))
    }

    /// The "Change permissions" fold of an editable role.
    async fn permissions(&self, db: &Db, scope: &Scope, details: &RoleDetails) -> Result<Html> {
        let options = permission_options(db, scope).await?;
        let mut draft = self.draft.clone().unwrap_or_else(|| {
            let stored = keys(details);
            Draft {
                shown: stored.clone(),
                ticked: stored,
            }
        });
        draft.forget_unoffered(&options);
        let picker = permission_picker(options, draft.ticked);
        let summary = format!("{} selected", picker.selected_count());
        let prompt = self
            .pages
            .step_up
            .inline_prompt(
                scope,
                &[crate::step_up::ROLE_CAPABILITY],
                &format!("/authz/roles/{}", self.id),
            )
            .await?;
        let step_up_error = if matches!(prompt, InlinePrompt::Hidden) {
            ""
        } else {
            &self.step_up_error
        };
        let form = render(PermissionsForm {
            shown: draft.shown.join(" "),
            permissions: render(picker)?,
            step_up: render_step_up(&prompt, step_up_error)?,
            save: render(Button {
                variant: ButtonVariant::Primary,
                id: "role-permissions-save",
                button_type: "submit",
                working: "Saving...",
                body: Html::text("Save permissions"),
                ..Button::default()
            })?,
        })?;
        render(Fold {
            id: "role-permissions-fold",
            title: "Change permissions",
            summary: &summary,
            open: self.draft.is_some() || !step_up_error.is_empty(),
            body: form,
        })
    }

    fn render(
        &self,
        details: &RoleDetails,
        owner: Option<&NamedOrganisation>,
        allowed: &Allowed,
        permissions: Option<Html>,
        known: &Known,
    ) -> Result<String> {
        let role = &details.role;
        let owner_name = owner_name(role, owner);
        let mut actions = Html::EMPTY;
        if allowed.copy {
            let href = format!("/authz/roles/create?copy={}", role.id);
            actions.push(&render(IconButton {
                id: "role-copy",
                href: &href,
                title: "Copy this role into a new one",
                ..IconButton::duplicate("Copy role")
            })?);
        }
        if allowed.delete {
            actions.push(&render(IconButton {
                id: "role-delete",
                button_type: "button",
                event: "ask-delete-role",
                title: "Delete this role",
                ..IconButton::delete("Delete role")
            })?);
        }
        actions.push(&render(BackLink {
            href: "/authz/roles",
            id: "role-back",
            title: "Back to roles",
            ..BackLink::default()
        })?);
        let mut html = render(Header {
            title: Html::text(&role.name),
            subtitle: role.code.as_deref().unwrap_or_default(),
            actions,
            ..Header::default()
        })?;
        let text_fact = |key: &str, value: &str| Fact {
            title: fields::get(key).label,
            value: Html::text(if value.is_empty() { "—" } else { value }),
            ..Fact::default()
        };
        let mut items = Vec::new();
        if allowed.update {
            items.push(Fact {
                title: fields::get("name").label,
                value: render(InlineEdit {
                    field: InlineField {
                        save_event: "save-role-field".into(),
                        status: self.statuses.get("name"),
                        ..InlineField::new(
                            "role-name",
                            "name",
                            fields::get("name").label,
                            &role.name,
                        )
                    },
                })?,
                ..Fact::default()
            });
        }
        items.push(Fact {
            title: fields::get("is_system").label,
            value: render(scope_badge(role))?,
            ..Fact::default()
        });
        items.push(if allowed.update {
            Fact {
                title: fields::get("description").label,
                value: render(InlineLongText {
                    field: InlineField {
                        save_event: "save-role-field".into(),
                        status: self.statuses.get("description"),
                        ..InlineField::new(
                            "role-description",
                            "description",
                            fields::get("description").label,
                            &role.description,
                        )
                        .allow_empty()
                        .placeholder("—")
                    },
                    rows: 3,
                })?,
                ..Fact::default()
            }
        } else {
            text_fact("description", &role.description)
        });
        items.push(text_fact("company_id", &owner_name));
        items.push(Fact {
            title: fields::get("grant_all").label,
            value: Html::text(if role.grant_all { "Yes" } else { "No" }),
            ..Fact::default()
        });
        let facts = render(Facts {
            items,
            ..Facts::default()
        })?;
        html.push(&section(
            "role-details-heading",
            "role-summary",
            "Role Details",
            "",
            facts,
        )?);
        let vocabulary = crate::vocabulary()?;
        let chips: Vec<Chip<'_>> = details
            .capabilities
            .iter()
            .map(|granted| Chip {
                name: vocabulary.capability_name(&granted.key),
                key: &granted.key,
                reach: granted.reach,
            })
            .collect();
        let mut capabilities = render(CapabilityList {
            grant_all: role.grant_all,
            capabilities: &chips,
        })?;
        if let Some(fold) = permissions {
            capabilities = render(EditableCapabilities {
                list: capabilities,
                fold,
            })?;
        }
        html.push(&section(
            "role-capabilities-heading",
            "role-capabilities-card",
            "Capabilities",
            "",
            capabilities,
        )?);
        let rows = details
            .principals
            .iter()
            .map(|user| {
                let name = match user_principal(*user) {
                    Some(principal) => {
                        person(known, format!("role-principal-{user}-name"), principal)?
                    }
                    None => Html::text(&format!("User {user}")),
                };
                let mut row = FlexRow::new(user.to_string())
                    .slot(
                        "principal_type",
                        render(Badge::status(BadgeKind::Neutral, "User"))?,
                    )
                    .slot("principal_id", name)
                    .slot(
                        "company_id",
                        render(TextCell {
                            class: "tabular-nums text-ink-muted",
                            text: "—",
                        })?,
                    );
                row.dom_id = Some(format!("principal-role-{user}"));
                Ok(row)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut principals = FlexTable::new("role-principals", self.columns.flex_columns(), rows);
        self.columns.apply_to(&mut principals);
        principals.caption = "Principals";
        principals.framed = false;
        if details.principals.is_empty() {
            principals.empty = Some(TableEmpty::Content(Html::text("Nobody has this role yet.")));
        }
        html.push(&section(
            "role-principals-heading",
            "role-principals-card",
            "Principals",
            "",
            render(principals)?,
        )?);
        if self.confirming_delete && allowed.delete {
            let consequence = format!("Delete the {} role?", role.name);
            html.push(&render(
                ConfirmDialog {
                    id: "role-delete-confirm",
                    consequence: &consequence,
                    detail: "Nobody holds this role. This cannot be undone.",
                    confirm: "Delete role",
                    working: "Deleting...",
                    confirm_event: "delete-role",
                    cancel_event: "cancel-delete-role",
                }
                .destructive(),
            )?);
        }
        Ok(render(bilibi_ui::Page {
            variant: PageVariant::Detail,
            body: html,
            ..bilibi_ui::Page::default()
        })?
        .as_str()
        .to_owned())
    }

    /// One AI Connect contract on this page, as the page's own event.
    async fn submit(
        &self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        event: &str,
        contract: &'static str,
        input: Value,
    ) -> std::result::Result<Value, PageWriteError> {
        self.pages
            .writer
            .get()
            .map_err(PageWriteError::Backend)?
            .submit(db, scope, credential, event, contract, input)
            .await
    }

    /// A refused write in the page's words; a lost session or a failure
    /// stays an error.
    fn refusal(error: Error) -> Result<String> {
        match error {
            Error::Forbidden => Ok("You do not have permission to change this role.".into()),
            Error::Refused(message) => Ok(message),
            Error::Invalid => {
                Ok("This role cannot take that change. Check the role and try again.".into())
            }
            error if error.is_conflict() => {
                Ok("Someone else changed this role meanwhile. Check it and try again.".into())
            }
            error => Err(error),
        }
    }

    async fn save_field(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<()> {
        let field = match value["field"].as_str() {
            Some("name") => "name",
            Some("description") => "description",
            _ => return Err(Error::Invalid),
        };
        let submitted = value["value"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let label = fields::get(field).label;
        let input = json!({"role_id": self.id, field: submitted});
        let status = match self
            .submit(
                db,
                scope,
                credential,
                "save-role-field",
                "base.authz_agent.role.update",
                input,
            )
            .await
        {
            Ok(_) => CommitStatus::Saved,
            Err(PageWriteError::Fields(mut fields)) => {
                let reasons = fields.remove(field).unwrap_or_default();
                let reasons = reasons.iter().map(String::as_str).collect::<Vec<_>>();
                CommitStatus::refusal(label, &submitted, &reasons)
            }
            Err(PageWriteError::Backend(error)) => CommitStatus::Error(Self::refusal(error)?),
        };
        self.statuses.put(field, status);
        Ok(())
    }

    /// Save the person's ticks and unticks on the role's capabilities as
    /// they are stored now. Returns the notice.
    async fn save_permissions(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
        value: &Value,
    ) -> Result<Option<(StatusKind, String)>> {
        let mut draft = Draft::posted(value);
        // Kept as posted, so a refused save loses none of the person's ticks.
        self.draft = Some(draft.clone());
        draft.forget_unoffered(&permission_options(db, scope).await?);
        let keys = {
            let client = db.get().await?;
            let companies = self
                .pages
                .grants
                .visible_companies(&**client, scope)
                .await?;
            let details = roles::get(&**client, scope, &companies, self.id)
                .await?
                .ok_or(Error::NotFound)?;
            draft.applied_to(keys(&details))
        };
        let post = StepUpCode::posted(value);
        let presented = bilibi_step_up::present_inline(scope, post.code, post.method);
        let input = json!({"role_id": self.id, "capabilities": keys});
        match self
            .submit(
                db,
                &presented,
                credential,
                "save-role-permissions",
                "base.authz_agent.role.update",
                input,
            )
            .await
        {
            Ok(_) => {
                self.draft = None;
                self.step_up_error.clear();
                Ok(Some((StatusKind::Success, "Permissions saved.".into())))
            }
            Err(PageWriteError::Backend(Error::StepUpRequired { reason, .. })) => {
                self.step_up_error =
                    bilibi_step_up::inline_refusal(reason, post.field_posted).to_owned();
                Ok(None)
            }
            Err(PageWriteError::Fields(fields)) => Ok(Some((
                StatusKind::Error,
                fields
                    .into_values()
                    .flatten()
                    .map(|message| format!("Permissions were not saved: a permission {message}."))
                    .next()
                    .unwrap_or_else(|| "Permissions were not saved.".into()),
            ))),
            Err(PageWriteError::Backend(error)) => Ok(Some((
                StatusKind::Error,
                format!("Permissions were not saved. {}", Self::refusal(error)?),
            ))),
        }
    }

    async fn delete(
        &mut self,
        db: &mut Db,
        scope: &Scope,
        credential: &str,
    ) -> Result<std::result::Result<LiveBody, String>> {
        self.confirming_delete = false;
        let input = json!({"role_id": self.id});
        match self
            .submit(
                db,
                scope,
                credential,
                "delete-role",
                "base.authz_agent.role.delete",
                input,
            )
            .await
        {
            Ok(_) => {
                let client = db.get().await?;
                let to = if crate::decide(&**client, scope, roles::LIST).await?.allowed {
                    "/authz/roles"
                } else {
                    "/"
                };
                Ok(Ok(LiveBody {
                    redirect: Some(to.into()),
                    flash: Some((StatusKind::Success, "Role deleted.".into())),
                    ..LiveBody::default()
                }))
            }
            Err(PageWriteError::Fields(fields)) => Ok(Err(fields
                .into_values()
                .flatten()
                .next()
                .unwrap_or_else(|| "This role cannot be deleted.".into()))),
            Err(PageWriteError::Backend(error)) => Ok(Err(Self::refusal(error)?)),
        }
    }
}

/// The capability keys a role grants.
fn keys(details: &RoleDetails) -> Vec<String> {
    details
        .capabilities
        .iter()
        .map(|granted| granted.key.clone())
        .collect()
}

/// The ticked capability keys a permission form posts, sorted, once each.
fn posted_keys(value: &Value) -> Vec<String> {
    let mut keys = match &value["capability_keys[]"] {
        Value::Array(keys) => keys
            .iter()
            .filter_map(Value::as_str)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
            .collect(),
        Value::String(key) if !key.is_empty() => vec![key.clone()],
        _ => Vec::new(),
    };
    keys.sort_unstable();
    keys.dedup();
    keys
}

impl LiveState<Scope, Error> for RoleShow {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        let db = request.db;
        Box::pin(async move {
            let mut notice = None;
            match request.input {
                LiveInput::Refresh => {}
                LiveInput::Params(_) => return Err(Error::Invalid),
                LiveInput::Event(value) => match value.get("type").and_then(Value::as_str) {
                    Some("grid") => {
                        let values = value
                            .as_object()
                            .into_iter()
                            .flatten()
                            .filter_map(|(key, value)| {
                                Some((key.clone(), value.as_str()?.to_owned()))
                            })
                            .collect();
                        self.columns.handle(&values);
                    }
                    Some("save-role-field") => {
                        self.save_field(db, request.scope, request.credential, value)
                            .await?;
                    }
                    Some("role-permissions-change") => {
                        self.draft = Some(Draft::posted(value));
                    }
                    Some("save-role-permissions") => {
                        notice = self
                            .save_permissions(db, request.scope, request.credential, value)
                            .await?;
                    }
                    Some("ask-delete-role") => self.confirming_delete = true,
                    Some("cancel-delete-role") => self.confirming_delete = false,
                    Some("delete-role") => {
                        match self.delete(db, request.scope, request.credential).await? {
                            Ok(body) => return Ok(body),
                            Err(message) => notice = Some((StatusKind::Error, message)),
                        }
                    }
                    _ => return Err(Error::Invalid),
                },
            }
            let (html, _name) = self.view(db, request.scope).await?;
            Ok(LiveBody {
                html,
                notice,
                ..LiveBody::default()
            })
        })
    }
}
