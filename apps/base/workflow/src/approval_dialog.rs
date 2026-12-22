//! The one dialog behind every approval write: the reason, the 2FA code when a
//! decision owes one, and the button that does it, in one form. The code goes
//! with the submit it covers, so nothing the person entered is asked twice.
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
}

/// The 2FA part of an open dialog.
pub(crate) struct Code {
    html: Html,
    /// No code can be given yet, so the button waits.
    blocked: bool,
    /// Giving the check leaves the page, so the address must bring the dialog back.
    pub leaves_page: bool,
}

impl Dialog {
    /// The vote on `seat` of the request as the page shows it. The owner checks
    /// every version in it again inside the decision's transaction.
    pub fn decision(
        case: ApprovalCase,
        item: &ApprovalItem,
        seat: &str,
        approve: bool,
    ) -> Result<Self> {
        if !item.seats.iter().any(|open| open == seat) {
            return Err(Error::Forbidden);
        }
        let request = &item.request;
        let stage = request
            .stages
            .get(request.stage_index)
            .ok_or(Error::Invalid)?;
        let seat = stage
            .seats
            .iter()
            .find(|s| s.key == seat)
            .ok_or(Error::Invalid)?;
        let action = case
            .decisions
            .iter()
            .find(|a| a.capability == seat.capability)
            .ok_or(Error::Invalid)?;
        let input = json!({"request":request.id,"version":request.version,"subject_version":item.subject_version,"stage":stage.key,"seat":seat.key,"routing_version":request.routing_version,"approve":approve,"key":format!("approval:{}",uuid::Uuid::new_v4()),"input":{}});
        let (title, detail, verb) = if approve {
            (
                "Approval decision",
                "Your approval is recorded now, and the request advances only after every required decision.",
                "Approve",
            )
        } else {
            (
                "Request rejection",
                "Give a reason because one rejection ends the whole request.",
                "Reject",
            )
        };
        Ok(Self {
            contract: action.contract,
            input,
            title: title.into(),
            detail: detail.into(),
            verb: verb.into(),
            destructive: !approve,
            reason_label: "Reason",
            step_up: case.step_up,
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

    pub fn render(&self, reason: &str, error: &str, code: Code) -> Result<Html> {
        let mut body = render(
            field("reason", self.reason_label, reason)
                .kind(InputKind::Textarea)
                .attrs(Attrs {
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
