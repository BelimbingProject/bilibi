//! What a browser form shows for step-up, using the same window as `require`.
use crate::{Method, StepUp};
use bilibi_database::{Error, Result};
use bilibi_tenancy::Scope;

/// Existing authenticator refusal. Shown when the code was refused.
pub const WRONG_CODE_LINE: &str =
    "That code was not accepted. Enter the current code from your authenticator app.";
/// Existing authenticator prompt. Shown when the field was empty, and when the
/// window ran out between render and submit.
///
/// TODO(copy): there is no existing sentence for a window that expired between
/// render and submit, so that case reuses this line.
pub const ENTER_CODE_LINE: &str = "Enter the current code from your authenticator app.";
/// Existing lockout line.
pub const LOCKED_LINE: &str =
    "Too many wrong codes. Wait a while, then try again with a fresh code.";

/// Whether a protected form asks for a code, sets one up, or cannot.
#[derive(Clone)]
pub enum InlinePrompt {
    /// Every key's window still holds, or the form named no protected operation.
    Hidden,
    /// Show the six boxes. `methods` has one entry per enrolled factor.
    Code { methods: Vec<Method> },
    /// The holder has no second factor. `href` opens setup.
    Setup { href: String },
    /// The session is impersonating, so a code cannot be accepted.
    Unavailable,
}

impl StepUp {
    /// What to render for `keys` right now. Does not spend a code or write
    /// audit. A form omits the field while a previous check still covers the
    /// action, which under "ask every time" means a fresh unused one.
    pub async fn inline_prompt(
        &self,
        scope: &Scope,
        keys: &[&str],
        back: &str,
    ) -> Result<InlinePrompt> {
        if keys.is_empty() {
            return Ok(InlinePrompt::Hidden);
        }
        let mut ask = false;
        for key in keys {
            if !self.covers_action(scope, key).await? {
                ask = true;
                break;
            }
        }
        if !ask {
            return Ok(InlinePrompt::Hidden);
        }
        if scope.impersonator().is_some() {
            return Ok(InlinePrompt::Unavailable);
        }
        let methods = self.enrolled_methods(scope).await?;
        if methods.is_empty() {
            let href = self.prompt(scope, back).await.unwrap_or_default();
            return Ok(InlinePrompt::Setup { href });
        }
        Ok(InlinePrompt::Code { methods })
    }

    /// [`present_inline`] for one operation, honouring "ask every time": there
    /// the code covers this request only. Opening the session window with it
    /// would leave a fresh check behind, which a second action (or an agent
    /// holding this browser session) could spend without a code of its own.
    pub async fn present_for(
        &self,
        scope: &Scope,
        key: &str,
        code: &str,
        method: &str,
    ) -> Result<Scope> {
        if self.asks_every_time(scope, key).await? {
            return Ok(presented(scope, code, method));
        }
        Ok(present_inline(scope, code, method))
    }
}

/// The one line under the boxes after a refused submit. An empty string means
/// the form shows setup or the impersonation line instead of a code error.
/// `_field_posted` is false when the form was rendered without the field.
/// TODO(copy): that case has no sentence of its own, so it reuses the
/// enter-a-code line and the flag is unused until one exists.
pub fn inline_refusal(reason: &str, _field_posted: bool) -> &'static str {
    match reason {
        "invalid_code" => WRONG_CODE_LINE,
        "locked" => LOCKED_LINE,
        "not_enrolled" | "impersonating" | "unavailable" => "",
        _ => ENTER_CODE_LINE,
    }
}

/// The scope the action runs under. A blank code is not presented, so
/// `require` still applies the window. A method id qualifies the code when
/// more than one factor is enrolled.
pub fn present_inline(scope: &Scope, code: &str, method: &str) -> Scope {
    presented(scope, code, method).opening_step_up_window()
}

fn presented(scope: &Scope, code: &str, method: &str) -> Scope {
    let code = code.trim();
    if code.is_empty() {
        return scope.clone();
    }
    let qualified = if method.is_empty() || code.contains(':') {
        code.to_owned()
    } else {
        format!("{method}:{code}")
    };
    scope.clone().presenting_step_up(&qualified)
}

/// Turn a facade refusal into the line the form shows, leaving every other
/// error to the caller. `Ok(Ok(value))` acted. `Ok(Err(line))` acted on nothing.
pub fn inline_result<T>(
    result: Result<T>,
    field_posted: bool,
) -> Result<std::result::Result<T, &'static str>> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(Error::StepUpRequired { reason, .. }) => Ok(Err(inline_refusal(reason, field_posted))),
        Err(error) => Err(error),
    }
}
