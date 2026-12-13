use std::{
    path::Path,
    process::Command,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use bilibi_base::{
    datetime::{DisplayContext, Format, Precision},
    system::Role,
};
use bilibi_module_registry::Composition;
use bilibi_ui::{BuildTime, VersionBadge};

pub(super) fn application_version(
    role: Role,
    composition: &Composition,
    display: &DisplayContext,
) -> Option<VersionBadge> {
    if role == Role::Dev {
        return Some(development_badge(composition, display));
    }

    let exe = std::env::current_exe().ok()?;
    let bytes = std::fs::read(exe.parent()?.join("release.json")).ok()?;
    let record: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let setup = &record["setup"];
    let tag = setup["tag"].as_str()?;
    let date = setup["released"]
        .as_str()?
        .parse::<jiff::civil::Date>()
        .ok()?;
    if let Some(nightly) = tag.strip_prefix("nightly-") {
        let built = setup["built_at"]
            .as_str()
            .and_then(|at| at.parse::<jiff::Timestamp>().ok());
        return nightly_badge(nightly, built, display);
    }
    let text = tag
        .strip_prefix("app-")
        .or_else(|| tag.strip_prefix("setup-"))?
        .to_owned();
    Some(VersionBadge {
        text,
        title: format!("Application release {tag} · {}", display.render_date(date)),
        built: None,
    })
}

/// A development build says which commit and when the running program was
/// built, so `./bilibi update` is visible: `v0.2.1 · abc1234 · built 14:07`,
/// with the commit and build time in the tooltip. The commit is the one
/// `build.rs` recorded for this binary, never the checkout's current HEAD.
fn development_badge(composition: &Composition, display: &DisplayContext) -> VersionBadge {
    let mut text = format!("v{}", composition.version);
    let mut title = "Development build".to_owned();
    if working_tree_dirty() {
        text.push_str(" *");
        title.push_str(" · uncommitted changes");
    }
    if let Some(commit) = composition.commit {
        text.push_str(" · ");
        text.push_str(short(commit));
        title.push_str(" · ");
        title.push_str(commit);
        if let Some(subject) = commit_subject(commit) {
            title.push(' ');
            title.push_str(&subject);
        }
    }
    for container in &composition.containers {
        let Some(commit) = container.commit else {
            continue;
        };
        title.push_str(" · ");
        title.push_str(&container.display_name());
        title.push(' ');
        title.push_str(short(commit));
        if let Some(version) = container.version {
            title.push_str(" v");
            title.push_str(version);
        }
    }

    let built = build_time().map(|at| {
        let rendered = display.render(at, Format::DateTime, Precision::Minute);
        let zone = jiff::tz::TimeZone::get(&display.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
        text.push_str(" · built ");
        BuildTime {
            format: "time",
            short_company: at.to_zoned(zone).strftime("%H:%M").to_string(),
            short_utc: at
                .to_zoned(jiff::tz::TimeZone::UTC)
                .strftime("%H:%M")
                .to_string(),
            instant: bilibi_ui::Instant::new(
                &rendered.iso,
                &rendered.text,
                &rendered.company,
                &rendered.utc,
                rendered.mode.as_str(),
            ),
        }
    });
    if built.is_some() {
        title.push_str(" · ");
    }
    VersionBadge { text, title, built }
}

/// The running executable's modification time, which is when the build linked
/// it. A build script timestamp would go stale on an incremental rebuild.
fn build_time() -> Option<jiff::Timestamp> {
    let exe = std::env::current_exe().ok()?;
    jiff::Timestamp::try_from(exe.metadata().ok()?.modified().ok()?).ok()
}

/// The subject of the commit the binary was built from, read from the
/// checkout's Git history and cached for the process. A commit that is no
/// longer in the checkout contributes nothing.
fn commit_subject(commit: &str) -> Option<String> {
    static SUBJECT: OnceLock<Option<String>> = OnceLock::new();
    SUBJECT
        .get_or_init(|| {
            let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            let output = Command::new("git")
                .arg("--no-optional-locks")
                .arg("-C")
                .arg(root)
                .args(["show", "-s", "--format=%s", commit])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let subject = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            (!subject.is_empty()).then_some(subject)
        })
        .clone()
}

fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// A nightly (`nightly-YYYY-MM-DD`, or `nightly-YYYY-MM-DD-HHMM` when one day
/// has several) says when it was built: `build mmdd-hhmm` in the top-bar time
/// zone from the record's `built_at` instant, or `build mmdd` from the tag's
/// date when the record has no valid `built_at`.
fn nightly_badge(
    nightly: &str,
    built: Option<jiff::Timestamp>,
    display: &DisplayContext,
) -> Option<VersionBadge> {
    let (day, time) = nightly.split_at_checked(10)?;
    let date = day.parse::<jiff::civil::Date>().ok()?;
    let time_ok = time.is_empty()
        || time.strip_prefix('-').is_some_and(|hhmm| {
            hhmm.len() == 4
                && hhmm.bytes().all(|byte| byte.is_ascii_digit())
                && &hhmm[..2] < "24"
                && &hhmm[2..] < "60"
        });
    if day != date.to_string() || !time_ok {
        return None;
    }
    let Some(built) = built else {
        return Some(VersionBadge {
            text: format!("build {}", date.strftime("%m%d")),
            title: format!("Nightly build, {}", display.render_date(date)),
            built: None,
        });
    };
    let short = |zone: jiff::tz::TimeZone| built.to_zoned(zone).strftime("%m%d-%H%M").to_string();
    let short_utc = short(jiff::tz::TimeZone::UTC);
    let short_company = jiff::tz::TimeZone::get(&display.timezone)
        .map(short)
        .unwrap_or_else(|_| short_utc.clone());
    let rendered = display.render(built, Format::DateTime, Precision::Minute);
    Some(VersionBadge {
        text: "build ".to_owned(),
        title: "Nightly build, ".to_owned(),
        built: Some(BuildTime {
            format: "build",
            short_company,
            short_utc,
            instant: bilibi_ui::Instant::new(
                &rendered.iso,
                &rendered.text,
                &rendered.company,
                &rendered.utc,
                rendered.mode.as_str(),
            ),
        }),
    })
}

fn working_tree_dirty() -> bool {
    static DIRTY: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut cache = DIRTY.lock().expect("dirty state cache");
    if let Some((checked, dirty)) = *cache {
        if checked.elapsed() < Duration::from_secs(2) {
            return dirty;
        }
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let dirty = |path: &Path| {
        Command::new("git")
            .arg("--no-optional-locks")
            .arg("-C")
            .arg(path)
            .args(["status", "--porcelain"])
            .output()
            .is_ok_and(|output| output.status.success() && !output.stdout.is_empty())
    };
    let changed = dirty(&root)
        || ["domains", "extensions"].iter().any(|layer| {
            std::fs::read_dir(root.join("apps").join(layer))
                .into_iter()
                .flatten()
                .flatten()
                .map(|entry| entry.path())
                .any(|path| path.join(".git").exists() && dirty(&path))
        });
    *cache = Some((Instant::now(), changed));
    changed
}
