//! The server files published beside a setup archive: the service files and
//! server commands, and the installer program. The update brings them so an
//! existing server needs no manual step. Root checks their proof before use.
use super::{normalize_digest, Pin};
use crate::{transport, Software};
use bilibi_tenancy::Scope;
use serde_json::Value;
use std::path::Path;

const LIMIT: u64 = 256 * 1024 * 1024;
const PROOF_LIMIT: u64 = 64 * 1024;

/// Saves them into the received release's folder. The error is the reason the
/// server keeps the tools it has, for the owner to read.
pub(crate) async fn download(
    software: &Software,
    scope: &Scope,
    pin: &Pin,
    token: Option<&str>,
    release: &Value,
    into: &Path,
) -> Result<(), String> {
    if !software.paths()?.takes_server_tools() {
        return Err("this server cannot take them from an update yet. Run the installer command once on the server: https://github.com/BelimbingProject/bilibi/blob/main/docs/server-install.md#the-installer-service".into());
    }
    let asset = |name: &str| {
        release["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|asset| asset["name"].as_str() == Some(name))
            .and_then(|asset| {
                Some((
                    asset["id"].as_i64()?,
                    normalize_digest(asset["digest"].as_str()?)?,
                ))
            })
    };
    if asset(transport::SERVER_TOOLS_FILE).is_none() {
        return Err("this release came without them.".into());
    }
    let folder = into.join(transport::SERVER_TOOLS_DIR);
    transport::make_group_dir(&folder)
        .map_err(|error| format!("they could not be saved ({error})."))?;
    for name in transport::server_files(&pin.target) {
        for (name, limit) in [
            (name.clone(), LIMIT),
            (format!("{name}.proof.json"), PROOF_LIMIT),
        ] {
            // A GitHub-attested release has no proof files.
            let Some((id, digest)) = asset(&name) else {
                continue;
            };
            software
                .download_asset(
                    scope,
                    &pin.repository,
                    (id, &digest),
                    token,
                    &folder.join(&name),
                    limit,
                )
                .await?;
        }
    }
    Ok(())
}
