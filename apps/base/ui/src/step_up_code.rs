//! The inline 2FA code a protected form shows when the step-up window does not
//! already cover the action. Six boxes, one posted value, no extra copy.
use askama::Template;
use serde_json::Value;

use crate::{Html, ProofMethod};

/// Posted field names. Every protected form uses these so the server reads one
/// shape.
pub const STEP_UP_CODE_FIELD: &str = "step_up_code";
pub const STEP_UP_METHOD_FIELD: &str = "step_up_method";

/// What the form shows in the step-up slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepUpKind {
    /// Six digit boxes.
    Code,
    /// The holder has no second factor yet.
    Setup,
    /// An impersonated session cannot confirm.
    Unavailable,
}

/// Inline 2FA for a form that is about to perform a protected action.
///
/// Render it only when step-up is required now (`StepUp::inline_prompt`).
/// The form's own submit button sends the code. Without JavaScript the
/// fallback input is the posted value; the hook feeds that same input from
/// the boxes.
#[derive(Template, Clone, Debug)]
#[template(
    source = r#"{% import "forms.html" as forms %}{% call forms::step_up_code(code=self) %}{% endcall %}"#,
    ext = "html"
)]
pub struct StepUpCode {
    pub id: String,
    pub name: String,
    pub error: String,
    pub methods: Vec<ProofMethod>,
    pub kind: StepUpKind,
    pub setup_href: String,
}

impl StepUpCode {
    pub fn digits(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: STEP_UP_CODE_FIELD.to_owned(),
            error: String::new(),
            methods: Vec::new(),
            kind: StepUpKind::Code,
            setup_href: String::new(),
        }
    }

    pub fn error(mut self, error: impl Into<String>) -> Self {
        self.error = error.into();
        self
    }

    pub fn methods(mut self, methods: Vec<ProofMethod>) -> Self {
        self.methods = methods;
        self
    }

    pub fn setup(id: impl Into<String>, href: impl Into<String>) -> Self {
        Self {
            kind: StepUpKind::Setup,
            setup_href: href.into(),
            ..Self::digits(id)
        }
    }

    pub fn unavailable(id: impl Into<String>) -> Self {
        Self {
            kind: StepUpKind::Unavailable,
            ..Self::digits(id)
        }
    }

    pub fn digit_slots(&self) -> Vec<(usize, String)> {
        (0..6)
            // TODO(copy): the visual spec names this aria-label. No existing string matches it.
            .map(|index| (index, format!("Digit {} of 6", index + 1)))
            .collect()
    }

    pub fn invalid(&self) -> bool {
        !self.error.is_empty()
    }

    /// The code the live event carried. `field_posted` is false when the form
    /// did not include the field (the window still held at render).
    pub fn posted(value: &Value) -> StepUpPost<'_> {
        match value.get(STEP_UP_CODE_FIELD) {
            Some(Value::String(code)) => StepUpPost {
                field_posted: true,
                code,
                method: text(value, STEP_UP_METHOD_FIELD),
            },
            Some(_) => StepUpPost {
                field_posted: true,
                code: "",
                method: text(value, STEP_UP_METHOD_FIELD),
            },
            None => StepUpPost {
                field_posted: false,
                code: "",
                method: "",
            },
        }
    }
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// The inline code fields of one live event.
#[derive(Clone, Copy, Debug)]
pub struct StepUpPost<'a> {
    pub field_posted: bool,
    pub code: &'a str,
    pub method: &'a str,
}

/// What a form renders in its step-up slot. `Hidden` renders nothing.
pub enum StepUpSlot {
    Hidden,
    Code { methods: Vec<ProofMethod> },
    Setup { href: String },
    Unavailable,
}

impl StepUpSlot {
    /// The shared inline step-up block, or empty when the window still holds.
    pub fn render(&self, id: &str, error: &str) -> Result<Html, askama::Error> {
        let code = match self {
            Self::Hidden if error.is_empty() => return Ok(Html::EMPTY),
            Self::Setup { href } => StepUpCode::setup(id, href),
            Self::Unavailable => StepUpCode::unavailable(id),
            Self::Hidden | Self::Code { .. } => {
                let methods = match self {
                    Self::Code { methods } => methods.clone(),
                    _ => Vec::new(),
                };
                StepUpCode::digits(id).methods(methods).error(error)
            }
        };
        Html::render(&code)
    }
}

/// Map enrolled factor methods into the proof methods the boxes qualify.
pub fn proof_methods<'a>(
    methods: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Vec<ProofMethod> {
    methods
        .into_iter()
        .map(|(id, label)| ProofMethod::new(id, label, 6, true))
        .collect()
}
