//! The ChatGPT plugin download. The
//! settings page lives with the person's connections in `core/agent`.
//! Downloading grants no access. `AgentPlugins` keeps the self-service gate
//! at download.
use super::{AgentPlugins, PluginError};
use bilibi_database::Error;
use bilibi_tenancy::Scope;
use bilibi_ui::download::{Download, DownloadFuture, DownloadRequest, FileBody};
use std::sync::Arc;

pub const FILES: &str = "core/agent.files";
/// Why a saved or shared link to the plugin cannot download on an
/// installation without an HTTPS address, and what to do instead. AI Connect
/// hides the button there, and the card links back to it.
const HTTPS_REQUIRED: &str = "The ChatGPT plugin needs this installation on an HTTPS address. Ask your administrator to set one up, or connect an AI program on this computer from AI Connect.";
/// AI Connect, where the download is offered.
const AI_CONNECT: &str = "/settings/ai-connections";
#[derive(Clone)]
pub struct Pages {
    pub plugins: Arc<AgentPlugins>,
}

impl Download<Scope, Error> for Pages {
    fn serve<'a>(&'a self, request: DownloadRequest<'a, Scope>) -> DownloadFuture<'a, Error> {
        Box::pin(async move {
            if !request.query.is_empty() {
                return Err(Error::Invalid);
            }
            match self
                .plugins
                .download(request.db, request.scope, request.operation)
                .await
            {
                Ok(archive) => Ok(FileBody::attachment(
                    archive.bytes,
                    "application/zip",
                    &archive.filename,
                )),
                Err(PluginError::PersonRequired) => Err(Error::Forbidden),
                Err(PluginError::UnknownHarness) => Err(Error::NotFound),
                Err(PluginError::HttpsRequired) => Err(Error::Refused(HTTPS_REQUIRED.into())),
                Err(PluginError::Other(error)) => Err(error),
            }
        })
    }
    fn refusal_way_back(&self, _operation: &'static str) -> Option<(&'static str, &'static str)> {
        Some(("Open AI Connect", AI_CONNECT))
    }
}
