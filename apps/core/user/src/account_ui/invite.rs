//! The `/users/invite` form. It creates one pending tenant membership and
//! preassigns its selected roles through Authz's existing grant boundary.
//! `?user=<id>` (Change roles on an invited row of Users) starts from that
//! open invitation; sending it again replaces it with the new roles.
use super::*;
use crate::{contributions::INVITE, FieldError, InvitationInput};
use bilibi_agent_api::{page::Call, Error as ContractError};
use bilibi_database::Db;
use bilibi_step_up::InlinePrompt;
use bilibi_ui::{
    page::{LiveBody, LiveFuture, LiveInput, LiveRequest, LiveState},
    BackLink, Button, ButtonVariant, Choice, Field, Header, InputKind, MultiSelect, PageVariant,
    StepUpCode, StepUpSlot,
};

#[derive(Template)]
#[template(path = "invitation_form.html")]
struct Form<'a> {
    invited: bool,
    name: Html,
    email: Html,
    company: Html,
    roles: Html,
    setup_required: bool,
    step_up: Html,
    submit: Html,
    cancel: Html,
    csrf: &'a str,
}

const ROLE_STEP_UP: &str = "base.authz.principal_role.set";
const GRANT_ALL_STEP_UP: &str = "base.authz.grant_all_role.assign";

fn step_up_keys(roles: &[bilibi_authz::roles::RoleSummary], selected: &[i64]) -> Vec<&'static str> {
    if selected.is_empty() {
        return Vec::new();
    }
    let mut keys = vec![ROLE_STEP_UP];
    if selected
        .iter()
        .any(|id| roles.iter().any(|role| role.id == *id && role.grant_all))
    {
        keys.push(GRANT_ALL_STEP_UP);
    }
    keys
}

/// The line under Roles: what each chosen role lets the person do. A built-in
/// role's contributed description is authoritative, since its stored row may
/// still hold the old placeholder; a custom role shows its own description.
fn describe_roles(roles: &[bilibi_authz::roles::RoleSummary], selected: &[i64]) -> String {
    let vocabulary = bilibi_authz::vocabulary().ok();
    let mut described = Vec::new();
    for role in roles.iter().filter(|role| selected.contains(&role.id)) {
        let canonical = vocabulary
            .filter(|_| role.is_system)
            .and_then(|vocabulary| {
                role.code
                    .as_deref()
                    .and_then(|code| vocabulary.roles.get(code))
            })
            .map(|system| system.definition.description);
        let description = canonical.unwrap_or(&role.description).trim();
        let mut sentence = match description.is_empty() {
            true => role.name.clone(),
            false => format!("{}: {description}", role.name),
        };
        if !sentence.ends_with(['.', '!', '?']) {
            sentence.push('.');
        }
        described.push(sentence);
    }
    if described.is_empty() {
        return "Without a role, they can sign in but cannot open anything.".to_owned();
    }
    described.join(" ")
}

fn render_step_up(prompt: &InlinePrompt, error: &str) -> Result<Html> {
    let slot = match prompt {
        InlinePrompt::Hidden => StepUpSlot::Hidden,
        InlinePrompt::Setup { href } => StepUpSlot::Setup { href: href.clone() },
        InlinePrompt::Unavailable => StepUpSlot::Unavailable,
        InlinePrompt::Code { methods } => StepUpSlot::Code {
            methods: methods
                .iter()
                .map(|method| bilibi_ui::ProofMethod::new(method.id, method.label, 6, true))
                .collect(),
        },
    };
    slot.render("invitation-step-up", error)
        .map_err(|_| Error::Internal)
}

pub(crate) struct Invite {
    pages: Pages,
    input: InvitationInput,
    errors: Vec<FieldError>,
    notice: Option<(StatusKind, String)>,
    /// The line under the 2FA boxes after a refused send. Empty when there is none.
    step_up_error: String,
    invited: bool,
    /// The invited account `?user=` names, until its invitation is read.
    again: Option<i64>,
    /// The account, name and email whose open invitation this form sends again.
    replacing: Option<(i64, String, String)>,
    /// The roles of that invitation this inviter may not give.
    withheld: Vec<String>,
    /// Until the inviter touches the form, Staff is selected when they may
    /// give it; the invitation carries exactly what the form then posts.
    untouched: bool,
}

impl Invite {
    pub fn new(pages: Pages, query: &std::collections::HashMap<String, String>) -> Result<Self> {
        let again = match query.get("user") {
            Some(id) => {
                Some(bilibi_ui::params::positive_id(Some(id.as_str())).ok_or(Error::NotFound)?)
            }
            None => None,
        };
        Ok(Self {
            pages,
            input: InvitationInput::default(),
            errors: Vec::new(),
            notice: None,
            step_up_error: String::new(),
            invited: false,
            untouched: true,
            again,
            replacing: None,
            withheld: Vec::new(),
        })
    }

    /// Fills the form from the open invitation `?user=` names and notes the
    /// roles it carries that this inviter may not give; one no longer open
    /// leaves it blank.
    async fn start_from_invitation(&mut self, db: &Db, scope: &Scope) -> Result<()> {
        let Some(user) = self.again.take() else {
            return Ok(());
        };
        match self
            .pages
            .users
            .pending_member_invitation(db, scope, user)
            .await
        {
            Ok(Some((mut input, named))) => {
                let offered = self.grantable_roles(db, scope).await?;
                self.withheld = named
                    .into_iter()
                    .filter(|(id, _)| !offered.iter().any(|offer| offer.id == *id))
                    .map(|(_, name)| name)
                    .collect();
                input
                    .roles
                    .retain(|role| offered.iter().any(|offer| offer.id == *role));
                self.replacing = Some((user, input.name.clone(), input.email.clone()));
                self.input = input;
                self.untouched = false;
                if !self.withheld.is_empty() {
                    self.notice = Some((StatusKind::Error, self.withheld_notice()));
                }
            }
            Ok(None) => {
                self.notice = Some((
                    StatusKind::Error,
                    "That invitation is no longer open: it was accepted or revoked.".into(),
                ));
            }
            Err(Error::Forbidden) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn errors_for(&self, key: &str) -> Vec<String> {
        let label = match key {
            "name" => "Name",
            "email" => "Email",
            _ => "",
        };
        self.errors
            .iter()
            .filter(|error| error.field == key)
            .map(|error| bilibi_ui::error_sentence(label, &error.message))
            .collect()
    }

    async fn grantable_roles(
        &self,
        db: &Db,
        scope: &Scope,
    ) -> Result<Vec<bilibi_authz::roles::RoleSummary>> {
        let client = db.get().await?;
        self.pages.users.grantable_roles(&**client, scope).await
    }

    fn withheld_notice(&self) -> String {
        let (noun, verb) = if self.withheld.len() == 1 {
            ("role", "has")
        } else {
            ("roles", "have")
        };
        format!(
            "You cannot give the {} {noun}, which this invitation already {verb}. Ask someone who can give {} to change this invitation.",
            self.withheld.join(", "),
            if self.withheld.len() == 1 { "it" } else { "them" },
        )
    }

    async fn view(&mut self, db: &Db, scope: &Scope) -> Result<LiveBody> {
        let client = db.get().await?;
        let words = bilibi_grid::RecordWords::load(&**client, scope, "users").await?;
        let can_invite = bilibi_authz::holds(&**db.get().await?, scope, INVITE).await?;
        let roles = self.grantable_roles(db, scope).await?;
        let staff = roles
            .iter()
            .find(|role| role.is_system && role.code.as_deref() == Some(bilibi_authz::STAFF_ROLE))
            .map(|role| role.id);
        let selected = match staff {
            Some(staff) if self.untouched => vec![staff],
            _ => self.input.roles.clone(),
        };
        let field = |key: &str, label: &str| {
            let field = Field::in_form("invitation", key)
                .id(format!("invitation-{key}"))
                .label(words.field(key, label))
                .errors(self.errors_for(key))
                .attr("data-debounce", "300");
            if can_invite {
                field
            } else {
                field.disabled()
            }
        };
        let name = render(
            &field("name", "Name")
                .value(&self.input.name)
                .autocomplete("name")
                .placeholder("e.g. Alex Lee")
                .required(),
        )?;
        let mut email_field = field("email", "Email")
            .kind(InputKind::Email)
            .value(&self.input.email)
            .autocomplete("email")
            .placeholder("e.g. alex@example.com")
            .required();
        if self.replacing.is_some() {
            email_field = email_field.readonly().hint(
                "This address stays as it is. To use a different one, revoke this invitation and send a new one.",
            );
        }
        let email = render(&email_field)?;
        let company_label = self
            .pages
            .labels
            .labels(&**client, scope)
            .await?
            .record("companies", "Company");
        let companies = crate::invitation_company::companies(&**client, scope).await?;
        let chosen: Vec<i64> = if self.untouched && self.replacing.is_none() {
            crate::invitation_company::default_company(&**client, scope)
                .await?
                .into_iter()
                .collect()
        } else {
            self.input.companies.clone()
        };
        let chosen: Vec<i64> = chosen
            .into_iter()
            .filter(|id| companies.iter().any(|company| company.id == *id))
            .collect();
        let company_errors: Vec<String> = self
            .errors
            .iter()
            .filter(|error| error.field == "company")
            .map(|error| bilibi_ui::error_sentence(&company_label, &error.message))
            .collect();
        // A single-company tenant seats invited staff automatically in its sole
        // operating company without asking the inviter to pick a desk (ADR 19).
        let company = if companies.len() <= 1 && company_errors.is_empty() {
            Html::EMPTY
        } else {
            let mut field = MultiSelect::in_form("invitation", "companies")
                .id("invitation-company")
                .label(format!("{company_label} desks"))
                .placeholder("Choose one or more companies")
                .selection_label(":count company selected|:count companies selected")
                .options(
                    companies
                        .iter()
                        .map(|company| {
                            Choice::new(&company.name, company.id.to_string()).detail(&company.code)
                        })
                        .collect(),
                )
                .values(chosen.iter().map(ToString::to_string).collect())
                .errors(company_errors);
            field.name = "invitation[companies][]".into();
            if !can_invite {
                field.attrs.disabled = true;
            }
            render(&field)?
        };
        let mut roles_field = MultiSelect::in_form("invitation", "roles")
            .id("invitation-roles")
            .label("Roles")
            .placeholder("No roles preassigned")
            .selection_label(":count role selected|:count roles selected");
        roles_field = roles_field.hint(describe_roles(&roles, &selected));
        roles_field = roles_field
            .options(
                roles
                    .iter()
                    .map(|role| Choice::new(&role.name, role.id.to_string()))
                    .collect(),
            )
            .values(selected.iter().map(ToString::to_string).collect());
        roles_field.name = "invitation[roles][]".into();
        let step_up_keys = step_up_keys(&roles, &selected);
        let roles = render(&roles_field)?;
        let prompt = self
            .pages
            .users
            .step_up
            .inline_prompt(scope, &step_up_keys, "/users/invite")
            .await?;
        if matches!(prompt, InlinePrompt::Hidden) {
            self.step_up_error.clear();
        }
        let setup_required = matches!(prompt, InlinePrompt::Setup { .. });
        let step_up = render_step_up(&prompt, &self.step_up_error)?;
        let replacing = self.replacing.as_ref().map(|(_, name, _)| {
            format!("{name} has not accepted yet. Change the roles and send again: the new invitation replaces the open one, and its earlier link stops working.")
        });
        let mut body = render(&Header {
            title: Html::text("Invite user"),
            subtitle: replacing.as_deref().unwrap_or_default(),
            actions: render(&BackLink {
                href: "/users",
                id: "invitation-back",
                title: "Back to users",
                ..BackLink::default()
            })?,
            ..Header::default()
        })?;
        body.push(&render(&Form {
            invited: self.invited,
            name,
            email,
            company,
            roles,
            setup_required,
            step_up,
            submit: render(&Button {
                id: "invitation-send",
                button_type: "submit",
                variant: ButtonVariant::Primary,
                disabled: !can_invite
                    || self.invited
                    || !self.withheld.is_empty()
                    || setup_required,
                working: "Sending…",
                body: Html::text("Send invitation"),
                ..Button::default()
            })?,
            csrf: scope.csrf.as_str(),
            cancel: render(&Button {
                id: "invitation-cancel",
                button_type: "button",
                event: "cancel",
                variant: ButtonVariant::Secondary,
                body: Html::text("Cancel"),
                ..Button::default()
            })?,
        })?);
        Ok(LiveBody {
            html: render(&bilibi_ui::Page {
                id: "invitation-create-page",
                variant: PageVariant::Form,
                body,
                ..bilibi_ui::Page::default()
            })?
            .to_string(),
            notice: self.notice.take(),
            // The address keeps `?user=` while the form sends that invitation again.
            query: self
                .replacing
                .iter()
                .map(|(user, _, _)| ("user".to_owned(), user.to_string()))
                .collect(),
            redirect: self.invited.then(|| "/users?membership=invited".into()),
            flash: self.invited.then(|| {
                (
                    StatusKind::Success,
                    "Invitation created. The Users list shows when its email is sent.".into(),
                )
            }),
            ..LiveBody::default()
        })
    }
}

impl LiveState<Scope, Error> for Invite {
    fn update<'a>(&'a mut self, request: LiveRequest<'a, Scope>) -> LiveFuture<'a, Error> {
        Box::pin(async move {
            self.start_from_invitation(request.db, request.scope)
                .await?;
            if let LiveInput::Event(value) = request.input {
                let action = event(value)?;
                if action == "cancel" {
                    return Ok(LiveBody {
                        redirect: Some("/users".into()),
                        flash: Some((
                            StatusKind::Info,
                            "The invitation was not sent. Try again.".into(),
                        )),
                        ..LiveBody::default()
                    });
                }
                if !["validate", "invite"].contains(&action) {
                    return Err(Error::Invalid);
                }
                if self.invited {
                    return self.view(request.db, request.scope).await;
                }
                let fields = bilibi_ui::params::form_values_checked(
                    value,
                    "invitation",
                    bilibi_ui::params::FIELD_LIMIT,
                )
                .map_err(Error::refused)?;
                let mut roles = list(value, "invitation[roles][]")
                    .into_iter()
                    .filter_map(|role| role.parse::<i64>().ok())
                    .filter(|role| *role > 0)
                    .collect::<Vec<_>>();
                roles.sort_unstable();
                roles.dedup();
                let mut companies = list(value, "invitation[companies][]")
                    .into_iter()
                    .filter_map(|company| company.trim().parse::<i64>().ok())
                    .filter(|company| *company > 0)
                    .collect::<Vec<_>>();
                companies.sort_unstable();
                companies.dedup();
                self.untouched = false;
                self.input = InvitationInput {
                    name: fields.get("name").cloned().unwrap_or_default(),
                    email: match &self.replacing {
                        Some((_, _, email)) => email.clone(),
                        None => fields.get("email").cloned().unwrap_or_default(),
                    },
                    roles,
                    companies,
                };
                self.notice = None;
                if action == "invite" {
                    if !self.withheld.is_empty() {
                        self.notice = Some((StatusKind::Error, self.withheld_notice()));
                        return self.view(request.db, request.scope).await;
                    }
                    let offered = self
                        .grantable_roles(request.db, request.scope)
                        .await?
                        .into_iter()
                        .map(|role| role.id)
                        .collect::<Vec<_>>();
                    if self.input.roles.iter().any(|role| !offered.contains(role)) {
                        self.notice = Some((
                            StatusKind::Error,
                            "One of those roles can no longer be assigned.".into(),
                        ));
                        return self.view(request.db, request.scope).await;
                    }
                    self.errors = crate::memberships::validate_invitation_input(&self.input);
                    if !self.errors.is_empty() {
                        return self.view(request.db, request.scope).await;
                    }
                    let post = StepUpCode::posted(value);
                    let presented =
                        bilibi_step_up::present_inline(request.scope, post.code, post.method);
                    let call = Call {
                        scope: &presented,
                        credential: request.credential,
                        service: "core/user.pages",
                        event: "invite",
                        contract: crate::invitations_agent::CREATE,
                    };
                    let input = serde_json::json!({
                        "name": self.input.name.trim(),
                        "email": self.input.email.trim(),
                        "role_ids": self.input.roles,
                        "company_ids": self.input.companies,
                    });
                    match self.pages.contracts.submit(request.db, &call, input).await {
                        Ok(_) => self.invited = true,
                        Err(ContractError::InvalidInput(errors)) => {
                            for (field, messages) in errors {
                                let label = match field.as_str() {
                                    "name" => "name",
                                    "email" => "email",
                                    "company_id" | "company_ids" => "company",
                                    other if other.starts_with("company_ids[") => "company",
                                    _ => "roles",
                                };
                                self.errors.extend(messages.into_iter().map(|message| {
                                    FieldError {
                                        field: label,
                                        message,
                                    }
                                }));
                            }
                        }
                        Err(ContractError::Backend(Error::StepUpRequired { reason, .. })) => {
                            self.step_up_error =
                                bilibi_step_up::inline_refusal(reason, post.field_posted)
                                    .to_owned();
                        }
                        Err(ContractError::Backend(error @ Error::Unauthorized)) => {
                            return Err(error);
                        }
                        Err(
                            ContractError::Forbidden | ContractError::Backend(Error::Forbidden),
                        ) => {
                            self.notice = Some((
                                StatusKind::Error,
                                bilibi_ui::forbidden("send this invitation"),
                            ));
                        }
                        Err(ContractError::Backend(Error::Refused(reason))) => {
                            self.notice = Some((StatusKind::Error, reason));
                        }
                        Err(_) => {
                            self.notice = Some((
                                StatusKind::Error,
                                "The invitation was not sent. Try again.".into(),
                            ));
                        }
                    }
                } else {
                    // A company change posts the whole form. Do not mark an
                    // untouched name or email as blank until the invitation
                    // is sent; a value that is present is still checked.
                    self.errors = crate::memberships::validate_invitation_input(&self.input)
                        .into_iter()
                        .filter(|error| match error.field {
                            "name" => !self.input.name.trim().is_empty(),
                            "email" => !self.input.email.trim().is_empty(),
                            _ => true,
                        })
                        .collect();
                }
            }
            self.view(request.db, request.scope).await
        })
    }
}
