//! The first owner choice of the Tenants page: the radio group and address
//! the Add Tenant dialog shows, and the Choose owner dialog of a tenant with
//! no account (`core.tenant.tenant.add_owner`).
use crate::web::{fields, render};
use askama::Template;
use bilibi_database::Result;
use bilibi_tenancy::Scope;
use bilibi_ui::{Button, ButtonVariant, Choice, Field, Form, Html, InputKind, RadioGroup};
use serde_json::Value;

/// The radio values of the first owner choice.
pub(crate) const OWNER_NONE: &str = "none";
pub(crate) const OWNER_SELF: &str = "self";
pub(crate) const OWNER_OTHER: &str = "other";

/// The first owner choice while a dialog is open: nobody, the person's own
/// sign-in (shown by name and email, never as "me"), or another address.
#[derive(Clone, Debug)]
pub(crate) struct OwnerDraft {
    pub(crate) choice: String,
    pub(crate) email: String,
    pub(crate) errors: Vec<String>,
    /// Join as staff, ticked in the Add Tenant form.
    pub(crate) join: bool,
    /// The error shown under Join as staff.
    pub(crate) join_errors: Vec<String>,
}
impl OwnerDraft {
    pub(crate) fn new(choice: &str) -> Self {
        Self {
            choice: choice.into(),
            email: String::new(),
            errors: Vec::new(),
            join: false,
            join_errors: Vec::new(),
        }
    }
    /// Takes the posted choice and address, keeping a known choice only.
    pub(crate) fn take(&mut self, choice: Option<&str>, email: Option<&str>) {
        if let Some(choice) =
            choice.filter(|choice| [OWNER_NONE, OWNER_SELF, OWNER_OTHER].contains(choice))
        {
            self.choice = choice.into();
        }
        if let Some(email) = email {
            self.email = email.chars().take(256).collect();
        }
        self.errors.clear();
        self.join_errors.clear();
    }
    /// The `owner_email` to submit: `Ok(None)` for nobody, or the error shown
    /// under the address when another person was chosen without one.
    pub(crate) fn input(&mut self, scope: &Scope) -> Option<Option<String>> {
        // The operation refuses an owner who joins as staff too, so the
        // form says so before anything is created.
        if self.join && self.choice == OWNER_SELF {
            self.join_errors = vec!["You are the owner, so turn off Join as staff.".into()];
            return None;
        }
        match self.choice.as_str() {
            OWNER_OTHER if self.email.trim().is_empty() => {
                self.errors = vec!["Owner email can't be blank.".into()];
                None
            }
            OWNER_OTHER => Some(Some(self.email.trim().to_owned())),
            // The Add Tenant form always shows the address: one typed with
            // another choice is refused, never silently dropped.
            _ if !self.email.trim().is_empty() => {
                self.errors = vec![
                    "Owner email is only for Someone else, by email invitation. Choose it, or clear the address.".into(),
                ];
                None
            }
            OWNER_SELF => Some(Some(scope.email.clone())),
            _ => Some(None),
        }
    }
    /// The radio group and, for another person, their address. `form` names
    /// the create form's fields (`tenant[...]`); the owner dialog's are bare.
    pub(crate) fn render(&self, scope: &Scope, form: Option<&str>, hint: &str) -> Result<Html> {
        let mut options = Vec::with_capacity(3);
        if form.is_some() {
            options.push(Choice::new("No one for now", OWNER_NONE));
        }
        options.push(Choice::new(
            format!("{} ({})", scope.user_name, scope.email),
            OWNER_SELF,
        ));
        options.push(Choice::new(
            "Someone else, by email invitation",
            OWNER_OTHER,
        ));
        let group = match form {
            Some(form) => RadioGroup::in_form(form, "owner", options),
            None => RadioGroup::new("tenant-owner-choice", "owner", options),
        }
        .id("tenant-owner-choice")
        .label("First owner")
        .hint(hint)
        .value(self.choice.clone());
        let mut html = render(group)?;
        // The owner dialog reports each change and shows the address only
        // for Someone else. The Add Tenant form reports nothing until Create
        // (it keeps a typed draft across a remount), so it always shows it.
        let field = match form {
            Some(form) => Field::in_form(form, "owner_email").hint(
                "Only for Someone else: they get an email invitation to set up their own sign-in.",
            ),
            None if self.choice == OWNER_OTHER => Field::named("owner_email")
                .hint("They get an email invitation to set up their own sign-in.")
                .required(),
            None => return Ok(html),
        }
        .id("tenant-owner-email")
        .label(fields::OWNER_EMAIL.label)
        .kind(InputKind::Email)
        .attr("maxlength", "255")
        .value(self.email.clone())
        .errors(self.errors.clone());
        html.push(&render(field)?);
        if let Some(form) = form {
            html.push(&render(
                Field::in_form(form, "join_as_staff")
                    .id("tenant-join-as-staff")
                    .label(fields::JOIN_AS_STAFF.label)
                    .kind(InputKind::Switch)
                    .value(self.join.to_string())
                    .hint("You get the Staff role and a desk in the primary company, but not ownership.")
                    .errors(self.join_errors.clone()),
            )?);
        }
        Ok(html)
    }
}

/// What the person reads after the owner was chosen, and whether they became
/// an owner themselves (the top bar then needs a reload to list the tenant).
/// It follows the committed result, not the radio: Core User decides by the
/// address, so your own address typed as Someone else is still your sign-in.
/// `None` when the commit named no owner.
pub(crate) fn outcome(scope: &Scope, tenant: &str, result: &Value) -> Option<(String, bool)> {
    let owner = &result["result"]["owner"];
    if owner.is_null() {
        return None;
    }
    if owner["kind"] == "own_sign_in" {
        Some((
            format!(
                "{} ({}) is an owner of {tenant}. Choose it from the tenant name in the top bar to work in it.",
                scope.user_name, scope.email
            ),
            true,
        ))
    } else {
        Some((
            format!(
                "An owner invitation for {tenant} was created for {}. Its setup page shows whether the email was sent.",
                owner["email"].as_str().unwrap_or_default()
            ),
            false,
        ))
    }
}

/// The Choose owner dialog of a tenant with no account.
pub(crate) struct OwnerDialogDraft {
    pub(crate) id: i64,
    pub(crate) name: String,
    pub(crate) owner: OwnerDraft,
}
impl OwnerDialogDraft {
    /// Takes the posted choice and address. The address belongs to Someone
    /// else only: another choice drops it, so Make owner never refuses an
    /// address the dialog no longer shows.
    pub(crate) fn take(&mut self, choice: Option<&str>, email: Option<&str>) {
        self.owner.take(choice, email);
        if self.owner.choice != OWNER_OTHER {
            self.owner.email.clear();
        }
    }
    pub(crate) fn render(&self, scope: &Scope) -> Result<Html> {
        let (confirm, working) = if self.owner.choice == OWNER_OTHER {
            ("Send invitation", "Sending…")
        } else {
            ("Make owner", "Saving…")
        };
        let mut actions = render(Button {
            id: "tenant-owner-dialog-cancel",
            button_type: "button",
            event: "cancel_owner",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "tenant-owner-dialog-confirm",
            variant: ButtonVariant::Primary,
            button_type: "submit",
            working,
            body: Html::text(confirm),
            ..Button::default()
        })?);
        let body = Form {
            id: "tenant-owner-form",
            event: "owner_changed",
            change: true,
            body: self.owner.render(
                scope,
                None,
                "The owner can sign in to this tenant and invite its people.",
            )?,
            actions,
            ..Form::default()
        }
        .submit_event_keeping_draft("confirm_owner")
        .map_err(|_| bilibi_database::Error::Internal)?;
        render(OwnerDialog {
            consequence: &format!("Choose the first owner of {}.", self.name),
            detail: "Nobody can sign in to it yet. The choice is recorded in the audit trail.",
            body,
        })
    }
}

#[derive(Template)]
#[template(path = "tenant_owner.html")]
struct OwnerDialog<'a> {
    consequence: &'a str,
    detail: &'a str,
    body: Html,
}
