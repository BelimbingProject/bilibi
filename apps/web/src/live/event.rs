use super::*;
use serde::Deserialize;

fn page_target() -> String {
    "page".into()
}
/// A browser page instance asking to resume, and which of its mounts this is:
/// a newer sequence takes over an older socket of the same instance.
#[derive(Deserialize)]
pub(super) struct Resume {
    pub(super) id: String,
    pub(super) seq: u64,
}
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Event {
    Mount {
        path: String,
        #[serde(default)]
        params: HashMap<String, String>,
        /// Present only for the host-rendered 2FA cover. The socket verifies
        /// that this address still owes step-up before mounting the prompt.
        #[serde(default)]
        step_up_return: Option<String>,
        /// Short digest of the server-rendered HTTP body held by the browser on
        /// initial mount, allowing the server to skip re-rendering the shell.
        #[serde(default)]
        body_digest: Option<String>,
        /// Short digest of the shell the browser holds on initial mount, so a
        /// write that leaves the shell unchanged patches only the page body.
        #[serde(default)]
        shell_digest: Option<String>,
        /// The browser page instance, unchanged across its reconnects, so a
        /// remount can resume the state the last socket left.
        #[serde(default)]
        resume: Option<Resume>,
    },
    Navigate {
        path: String,
        #[serde(default)]
        params: HashMap<String, String>,
        #[serde(default)]
        step_up_complete: bool,
        /// A link, Back or Forward the browser opens in place (ADR 49). A
        /// page that cannot be shown that way is answered with a full load of
        /// its address, where HTTP draws the refusal, the 2FA cover or the
        /// page itself.
        #[serde(default)]
        in_place: bool,
    },
    /// `path` is the browser's pathname after Back or Forward inside a page
    /// marked `data-history="params"`; the host keeps the mounted state when
    /// that path belongs to the same page and remounts otherwise.
    Params {
        params: HashMap<String, String>,
        #[serde(default)]
        path: Option<String>,
    },
    #[serde(rename = "event")]
    Action {
        #[serde(default)]
        retry: bool,
        #[serde(default = "page_target")]
        target: String,
        payload: Value,
    },
    /// The files chosen in one of the target's file inputs (upload
    /// preflight): the target's `Uploads` registers each or refuses it, and
    /// the reply names the id to stream each accepted one under.
    Upload {
        #[serde(default = "page_target")]
        target: String,
        upload: String,
        entries: Vec<ClientEntry>,
        /// A resumable input's files' SHA-256, by entry `ref`.
        #[serde(default)]
        sha256: HashMap<String, String>,
    },
    /// The person removed an entry before acting on it.
    UploadCancel {
        #[serde(default = "page_target")]
        target: String,
        id: u64,
    },
    /// Opens the factor provider's setup/prompt inside `StepUpGate` on this
    /// page without leaving it (`[data-step-up-setup]`).
    StepUpSetup {},
    /// The tab went out of view or came back (`visibilitychange`). A hidden
    /// tab's page is not refreshed on the timer; coming back refreshes it at
    /// once. Transport state only: no page sees it and it is not activity.
    Visibility { hidden: bool },
}
impl Event {
    /// Whether it only opens or moves a page: one page load. An action asks
    /// every access question again, and what is drawn around it is a load of
    /// its own (`page_load::redraw`).
    pub(super) fn opens_page(&self) -> bool {
        matches!(
            self,
            Self::Mount { .. } | Self::Navigate { .. } | Self::Params { .. }
        )
    }
}

pub(super) fn decode(text: &str) -> (Option<u64>, Result<Event>) {
    // Separate transport metadata before decoding the strict module intent. Keep
    // valid request IDs even on rejection so the browser can acknowledge errors.
    let Ok(mut value) = serde_json::from_str::<Value>(text) else {
        return (None, Err(Error::Invalid));
    };
    let Some(object) = value.as_object_mut() else {
        return (None, Err(Error::Invalid));
    };
    let request_id = match object.remove("request_id") {
        None | Some(Value::Null) => None,
        Some(value) => match serde_json::from_value::<u64>(value) {
            Ok(id) => Some(id),
            Err(_) => return (None, Err(Error::Invalid)),
        },
    };
    (
        request_id,
        serde_json::from_value(value).map_err(|_| Error::Invalid),
    )
}
