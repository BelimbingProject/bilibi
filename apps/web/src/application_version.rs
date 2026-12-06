use std::{
    path::Path,
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

use bilibi_base::{
    datetime::{DisplayContext, Format, Precision},
    system::Role,
};
use bilibi_ui::{BuildTime, VersionBadge};

pub(super) fn application_version(
    role: Role,
    platform_version: &str,
    display: &DisplayContext,
) -> Option<VersionBadge> {
    if role == Role::Dev {
        let mut text = format!("v{platform_version}");
        let mut title = "Development build".to_owned();
        if working_tree_dirty() {
            text.push_str(" *");
            title.push_str(" · uncommitted changes");
        }
        return Some(VersionBadge {
            text,
            title,
            built: None,
        });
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
