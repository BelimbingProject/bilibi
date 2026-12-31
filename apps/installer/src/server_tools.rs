//! The service files, server commands, backup job and installer program that
//! come with a release. `scripts/lib/server-tools.sh` does the work as root and
//! checks the files itself; this module hands them over and words the outcome.
//! A failure here never fails the update: the release works with older tools.
use crate::layout::Layout;
use serde_json::{json, Value};
use std::{fs, path::Path, process::Command};

/// The folder of a received release that holds them, and the one in `incoming/`
/// where root takes them.
const FOLDER: &str = "server-tools";
const GUIDE: &str = "https://github.com/BelimbingProject/bilibi/blob/main/docs/server-install.md#the-installer-service";

/// Before the pause. `ready` says whether `apply` has something to install.
pub fn prepare(layout: &Layout, release: &Path, missing: Option<&str>) -> Value {
    let outcome = match missing {
        Some(why) => Err(why.to_owned()),
        None => hand_over(layout, release).and_then(|()| run(layout, "prepare")),
    };
    let _ = fs::remove_dir_all(layout.dir.join("incoming").join(FOLDER));
    match outcome {
        Ok(said) => {
            json!({"ready": said == "ready", "message": if said == "ready" { "" } else { &said }})
        }
        Err(why) => json!({"ready": false, "message": unchanged(&why)}),
    }
}
/// In the pause, before the new release starts. Returns the sentence to show.
pub fn apply(layout: &Layout) -> String {
    run(layout, "apply").unwrap_or_else(|why| unchanged(&why))
}
/// When the update switches back, before the earlier release starts.
pub fn undo(layout: &Layout) -> String {
    run(layout, "undo")
        .unwrap_or_else(|why| format!("The earlier server tools were not put back: {why}"))
}
/// Once verification passes, retire the rollback copy for this install.
pub fn finalize(layout: &Layout) {
    if let Err(why) = run(layout, "finalize") {
        eprintln!("Could not clear the server tools rollback files: {why}");
    }
}

fn unchanged(why: &str) -> String {
    format!("The service file and server tools were not updated: {why}")
}
fn hand_over(layout: &Layout, release: &Path) -> Result<(), String> {
    let from = release.join(FOLDER);
    if !from.is_dir() {
        return Err("this release came without them.".into());
    }
    let to = layout.dir.join("incoming").join(FOLDER);
    let _ = fs::remove_dir_all(&to);
    fs::rename(&from, &to).map_err(|error| format!("they could not be handed over ({error})."))
}
/// Runs one step as root and returns its last line, or what failed and what to
/// do next.
fn run(layout: &Layout, step: &str) -> Result<String, String> {
    let root = layout
        .dir
        .parent()
        .ok_or("the instance has no server folder.")?;
    if !root.join("lib/server-tools.sh").is_file() {
        return Err(format!(
            "this server cannot take them from an update yet. Run the installer command once on the server: {GUIDE}"
        ));
    }
    let output = Command::new("sudo")
        .arg("-n")
        .arg(root.join("install-server.sh"))
        .args(["refresh", &layout.name, step])
        .output()
        .map_err(|error| format!("the server command could not start ({error})."))?;
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    if output.status.success() {
        return Ok(text(&output.stdout)
            .lines()
            .last()
            .unwrap_or_default()
            .to_owned());
    }
    let errors = text(&output.stderr);
    let after = |prefix: &str| {
        errors
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix(prefix))
    };
    let why = after("install-server: ").map(ended).unwrap_or_else(|| {
        "the server command stopped. /var/log/bilibi-install-server.log may say why.".to_owned()
    });
    Err(match after("Next: ") {
        Some(next) => format!("{why} {}", ended(&capital(next))),
        None => why,
    })
}
fn capital(line: &str) -> String {
    let mut letters = line.chars();
    letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default()
}
/// With a full stop, except after a guide address, which stays usable as it is.
fn ended(line: &str) -> String {
    if line.contains("https://") || line.ends_with('.') {
        return line.to_owned();
    }
    format!("{line}.")
}
