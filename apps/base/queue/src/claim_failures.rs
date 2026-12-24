//! Groups repeated queue claim failures across all slots and reports recovery
//! with the outage interval and suppressed count.
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// How long an ongoing claim outage stays quiet before emitting a reminder.
const REMINDER_INTERVAL: Duration = Duration::from_secs(60);

struct Outage {
    started_at: Instant,
    last_emitted_at: Instant,
    last_class: String,
    total_suppressed: u64,
    since_last_emit: u64,
}

#[derive(Default)]
pub(crate) struct ClaimFailures {
    state: Mutex<Option<Outage>>,
}

impl ClaimFailures {
    pub(crate) fn record_failure(&self, class: &str) {
        let now = Instant::now();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match state.as_mut() {
            None => {
                *state = Some(Outage {
                    started_at: now,
                    last_emitted_at: now,
                    last_class: class.to_owned(),
                    total_suppressed: 0,
                    since_last_emit: 0,
                });
                drop(state);
                bilibi_module_registry::server_log!(
                    Error,
                    "queue claim infrastructure unavailable" =>
                    "queue claim infrastructure unavailable: {class}",
                    detail: class,
                    class = class
                );
            }
            Some(outage) => {
                outage.total_suppressed = outage.total_suppressed.saturating_add(1);
                outage.since_last_emit = outage.since_last_emit.saturating_add(1);
                outage.last_class = class.to_owned();
                if now.duration_since(outage.last_emitted_at) < REMINDER_INTERVAL {
                    return;
                }
                let interval = format_interval(now.duration_since(outage.started_at));
                let suppressed = outage.since_last_emit;
                outage.last_emitted_at = now;
                outage.since_last_emit = 0;
                drop(state);
                bilibi_module_registry::server_log!(
                    Error,
                    "queue claim infrastructure unavailable" =>
                    "queue claim infrastructure unavailable: {class} (ongoing for {interval}, {suppressed} suppressed since last report)",
                    detail: class,
                    class = class,
                    interval = interval,
                    suppressed = suppressed
                );
            }
        }
    }

    pub(crate) fn record_recovery(&self) {
        let outage = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let Some(outage) = outage else {
            return;
        };
        let interval = format_interval(outage.started_at.elapsed());
        let suppressed = outage.total_suppressed;
        let class = outage.last_class;
        bilibi_module_registry::server_log!(
            Warning,
            "queue claim infrastructure recovered" =>
            "queue claim infrastructure recovered after {interval} ({suppressed} suppressed, last: {class})",
            detail: class,
            interval = interval,
            suppressed = suppressed,
            class = class
        );
    }
}

fn format_interval(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs == 0 {
        format!("{}ms", duration.as_millis())
    } else if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m{}s", secs / 60, secs % 60)
    }
}
