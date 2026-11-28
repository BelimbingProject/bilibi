use std::{
    path::Path,
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

use bilibi_base::{
    datetime::{DisplayContext, Mode},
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
        return nightly_badge(nightly, display);
    }
    Some(VersionBadge {
        text: tag.strip_prefix("setup-")?.to_owned(),
        title: format!("{tag} · {}", display.render_date(date)),
        built: None,
    })
}

/// `build ddmm-hh:mm` for `nightly-YYYY-MM-DD-HHMM` (the time is UTC, shown in
/// the top-bar time zone); an old date-only tag shows `build ddmm`.
fn nightly_badge(nightly: &str, display: &DisplayContext) -> Option<VersionBadge> {
    let (day, time) = match nightly.len() {
        10 => (nightly, None),
        15 => {
            let (day, time) = nightly.split_at(10);
            (day, Some(time.strip_prefix('-')?))
        }
        _ => return None,
    };
    let date = day.parse::<jiff::civil::Date>().ok()?;
    if date.to_string() != day {
        return None;
    }
    let Some(time) = time else {
        return Some(VersionBadge {
            text: format!("build {}", date.strftime("%d%m")),
            title: format!("Nightly build, {}", display.render_date(date)),
            built: None,
        });
    };
    if !time.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let at = jiff::civil::DateTime::new(
        date.year(),
        date.month(),
        date.day(),
        time[..2].parse().ok()?,
        time[2..].parse().ok()?,
        0,
        0,
    )
    .ok()?;
    let instant = jiff::tz::TimeZone::UTC.to_timestamp(at).ok()?;
    let write = |zone: &jiff::tz::TimeZone| {
        let zoned = instant.to_zoned(zone.clone());
        (
            zoned.strftime("%d%m-%H:%M").to_string(),
            zoned.strftime("%-d %b %Y, %H:%M").to_string(),
        )
    };
    let utc = write(&jiff::tz::TimeZone::UTC);
    let company = jiff::tz::TimeZone::get(&display.timezone)
        .map(|zone| write(&zone))
        .unwrap_or_else(|_| utc.clone());
    let text = if display.mode == Mode::Company {
        &company
    } else {
        &utc
    };
    Some(VersionBadge {
        text: format!("build {}", text.0),
        title: format!("Nightly build, {}", text.1),
        built: Some(BuildTime {
            iso: instant.to_string(),
            mode: match display.mode {
                Mode::Company => "company",
                Mode::Local => "local",
                Mode::Utc => "utc",
            }
            .to_owned(),
            label: "build ".to_owned(),
            title_label: "Nightly build, ".to_owned(),
            short_company: company.0,
            short_utc: utc.0,
            long_company: company.1,
            long_utc: utc.1,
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
