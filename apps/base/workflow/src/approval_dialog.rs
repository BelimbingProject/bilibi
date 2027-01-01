//! The one dialog behind every approval write: the reason, the phrase that
//! confirms a permanent deletion, the 2FA code when a decision owes one, and the
//! button that does it, in one form. The code goes with the submit it covers, so
//! nothing the person entered is asked twice.
use crate::approval_web::{field, render};
use crate::{ApprovalCase, ApprovalItem, Engine};
use bilibi_database::{Error, Result};
use bilibi_step_up::{InlinePrompt, Method, StepUp};
use bilibi_tenancy::Scope;
use bilibi_ui::*;
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Clone)]
pub(crate) struct Dialog {
    pub case: ApprovalCase,
    pub contract: &'static str,
    pub input: Value,
    pub title: String,
    pub detail: String,
    pub verb: String,
    pub destructive: bool,
    pub reason_label: &'static str,
    /// The operation this write asks 2FA for. Only a decision has one.
    pub step_up: Option<&'static str>,
    /// What this approval deletes for good: the person types its name.
    pub deletes: Option<String>,
}

/// The 2FA part of an open dialog.
pub(crate) struct Code {
    html: Html,
    /// No code can be given yet, so the button waits.
    blocked: bool,
    /// Giving the check leaves the page, so the address must bring the dialog back.
    pub leaves_page: bool,
}

/// Only explicit owner refusals carry user-facing text. Never render a
/// database or transport error, or suggest retrying an uncertain commit.
pub(super) fn refusal(error: bilibi_agent_api::Error, action: &str) -> String {
    use bilibi_agent_api::Error as Contract;
    match error {
        Contract::Backend(Error::Refused(reason)) => reason,
        Contract::Forbidden | Contract::Backend(Error::Forbidden) => forbidden(action),
        Contract::NotFound | Contract::Backend(Error::NotFound) => {
            "This item is no longer available. Reload the page.".into()
        }
        error if error.is_conflict() => stale_record().into(),
        Contract::Backend(error) if error.commit_outcome_unknown() => {
            "Reload to see if the change was saved.".into()
        }
        Contract::InvalidInput(fields) if fields.contains_key("reason") => {
            "Check the reason and try again.".into()
        }
        _ => "The change was not saved. Try again.".into(),
    }
}

impl Dialog {
    pub(super) fn action(&self) -> &'static str {
        if self.contract == self.case.policy_contract {
            "change approval rules"
        } else if self.contract == self.case.delegation_contract
            || self.contract == self.case.revoke_contract
        {
            "change approval cover"
        } else if self.contract == self.case.recall_contract {
            "recall this request"
        } else if self.contract == self.case.review_contract {
            "review this exception"
        } else {
            "decide this request"
        }
    }

    pub(super) fn reason_required(&self, item: Option<&ApprovalItem>) -> bool {
        if let Some(approve) = self.input["approve"].as_bool() {
            !approve || item.is_none_or(|i| i.approval_reason_required)
        } else {
            self.contract != self.case.review_contract
        }
    }

    /// The vote on `seat` of the request as the page shows it. The owner checks
    /// every version in it again inside the decision's transaction.
    pub fn decision(
        case: ApprovalCase,
        item: &ApprovalItem,
        seat: &str,
        approve: bool,
    ) -> Result<Self> {
        let step = item.decision_step(case, seat, approve)?;
        let deletes = item.deletes.clone().filter(|_| approve);
        let (title, verb) = match (&deletes, approve) {
            (Some(name), _) => (format!("Approve permanent deletion of {name}"), "Approve"),
            (None, true) => ("Approval decision".into(), "Approve"),
            (None, false) => ("Request rejection".into(), "Reject"),
        };
        let mut detail = item.label.clone();
        if let Some(amount) = item.amount_text() {
            detail.push_str(&format!(" · {amount}"));
        }
        if let (Some(_), Some(warning)) = (&deletes, &item.warning) {
            detail.push_str(&format!(" · {warning}"));
        }
        Ok(Self {
            contract: step.operation,
            input: step.input,
            title,
            detail,
            verb: verb.into(),
            destructive: !approve || deletes.is_some(),
            reason_label: "Reason",
            step_up: case.step_up,
            deletes,
            case,
        })
    }

    /// The query that opens this decision again: the choice, the seat and the
    /// version the person was looking at, never the reason.
    pub fn address(&self) -> HashMap<String, String> {
        let Some(approve) = self.input["approve"].as_bool() else {
            return HashMap::new();
        };
        HashMap::from([
            (
                "decide".into(),
                if approve { "approve" } else { "reject" }.into(),
            ),
            (
                "seat".into(),
                self.input["seat"].as_str().unwrap_or_default().into(),
            ),
            (
                "version".into(),
                version(&self.input["version"], &self.input["subject_version"]),
            ),
        ])
    }

    /// The decision an [`address`](Self::address) names. `Conflict` when the
    /// request is no longer the one the person was deciding, `Forbidden` when it
    /// is not theirs to decide.
    pub fn reopen(
        engine: &Engine,
        item: Option<&ApprovalItem>,
        changed: bool,
        query: &HashMap<String, String>,
    ) -> Result<Option<Self>> {
        let approve = match query.get("decide").map(String::as_str) {
            Some("approve") => true,
            Some("reject") => false,
            _ => return Ok(None),
        };
        let item = item.ok_or(if changed {
            Error::Conflict
        } else {
            Error::Forbidden
        })?;
        let shown = version(&json!(item.request.version), &json!(item.subject_version));
        if query.get("version") != Some(&shown) {
            return Err(Error::Conflict);
        }
        let case = engine.approval_case(&item.request.case)?;
        let seat = query.get("seat").map(String::as_str).unwrap_or_default();
        Self::decision(case, item, seat, approve).map(Some)
    }

    /// Whether the check is given on a page of its own: this dialog has no
    /// operation to take a code for, or no enrolled method's code fits its boxes.
    pub async fn confirms_elsewhere(
        &self,
        step_up: Option<&StepUp>,
        scope: &Scope,
    ) -> Result<bool> {
        if self.step_up.is_none() {
            return Ok(true);
        }
        let methods = step_up
            .ok_or(Error::Internal)?
            .enrolled_methods(scope)
            .await?;
        Ok(!methods.is_empty() && !methods.iter().any(fits_boxes))
    }

    /// The 2FA the submit owes right now, on `id`'s page.
    pub async fn code(
        &self,
        step_up: Option<&StepUp>,
        scope: &Scope,
        id: i64,
        error: &str,
    ) -> Result<Code> {
        let prompt = match self.step_up {
            Some(key) => {
                let back = params::address(&format!("/workflow/approvals/{id}"), &self.address());
                step_up
                    .ok_or(Error::Internal)?
                    .inline_prompt(scope, &[key], &back)
                    .await?
            }
            None => InlinePrompt::Hidden,
        };
        let setup = matches!(prompt, InlinePrompt::Setup { .. });
        let blocked = setup || matches!(prompt, InlinePrompt::Unavailable);
        let elsewhere = self.step_up.is_some() && self.confirms_elsewhere(step_up, scope).await?;
        let slot = match prompt {
            InlinePrompt::Code { .. } if elsewhere => InlinePrompt::Hidden,
            InlinePrompt::Code { methods } => InlinePrompt::Code {
                methods: methods.into_iter().filter(fits_boxes).collect(),
            },
            prompt => prompt,
        };
        Ok(Code {
            html: step_up_slot(slot)
                .render("approval-code", error)
                .map_err(|_| Error::Internal)?,
            blocked,
            leaves_page: setup || elsewhere,
        })
    }

    pub fn render(
        &self,
        reason: &str,
        error: &str,
        phrase_error: &str,
        code: Code,
        item: Option<&ApprovalItem>,
    ) -> Result<Html> {
        let reason_label = format!(
            "{} ({})",
            self.reason_label,
            if self.reason_required(item) {
                "required"
            } else {
                "optional"
            }
        );
        let mut body = render(
            field("reason", &reason_label, reason)
                .kind(InputKind::Textarea)
                .attrs(Attrs {
                    required: self.reason_required(item),
                    maxlength: Some(self.case.reason_characters.to_string()),
                    ..Attrs::default()
                }),
        )?;
        if !error.is_empty() {
            body.push(&render(Alert {
                kind: StatusKind::Error,
                id: "approval-dialog-error",
                body: Html::text(error),
                ..Alert::default()
            })?);
        }
        if let Some(name) = &self.deletes {
            body.push(&render(
                ConfirmPhrase::new("approval-phrase", bilibi_tenancy::deletion_phrase(name))
                    .error(phrase_error),
            )?);
        }
        body.push(&code.html);
        let mut actions = render(Button {
            id: "approval-reason-dialog-cancel",
            button_type: "button",
            event: "cancel_dialog",
            body: Html::text("Cancel"),
            ..Button::default()
        })?;
        actions.push(&render(Button {
            id: "approval-reason-dialog-confirm",
            button_type: "submit",
            variant: if self.destructive {
                ButtonVariant::Danger
            } else {
                ButtonVariant::Primary
            },
            working: "Saving…",
            disabled: code.blocked,
            body: Html::text(&self.verb),
            ..Button::default()
        })?);
        let form = Form {
            id: "approval-reason",
            event: "reason_change",
            change: true,
            body,
            actions,
            ..Form::default()
        }
        .submit_event_keeping_draft_over_reload(&format!("approval.{}", self.contract))
        .map_err(|_| Error::Internal)?;
        render(Modal {
            id: "approval-reason-dialog",
            title: &self.title,
            cancel_event: "cancel_dialog",
            width: ModalWidth::Compact,
            description: &self.detail,
            role: "alertdialog",
            body: form,
            ..Modal::default()
        })
    }
}

/// Whether the method's code can be typed into the dialog's six digit boxes.
fn fits_boxes(method: &Method) -> bool {
    method.numeric && method.code_length == 6
}

fn version(request: &Value, subject: &Value) -> String {
    format!("{request}-{subject}")
}

/// The shared form slot for what Step-up says to ask.
pub(crate) fn step_up_slot(prompt: InlinePrompt) -> StepUpSlot {
    match prompt {
        InlinePrompt::Hidden => StepUpSlot::Hidden,
        InlinePrompt::Unavailable => StepUpSlot::Unavailable,
        InlinePrompt::Setup { href } => StepUpSlot::Setup { href },
        InlinePrompt::Code { methods } => StepUpSlot::Code {
            methods: methods
                .iter()
                .map(|m| ProofMethod::new(m.id, m.label, m.code_length, m.numeric))
                .collect(),
        },
    }
}
