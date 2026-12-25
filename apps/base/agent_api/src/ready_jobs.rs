//! A module supplies the task, the shared text sets the limits on unattended work.
use bilibi_module_registry::{Consumer, Entry, RegistryError};

pub const READY_JOBS: &str = "base/agent_api.ready_jobs";

pub struct ReadyJob {
    pub title: &'static str,
    /// Lower-case verb phrase without final punctuation.
    pub task: &'static str,
    /// Monday = 1 through Sunday = 7.
    pub weekday: i16,
    pub hour: i16,
}

impl ReadyJob {
    pub fn prompt(&self) -> String {
        let days = [
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
            "Sunday",
        ];
        format!(
            "Every {} at {:02}:00, {}, only preparing the result for my review and never sending or paying anything.",
            days[(self.weekday - 1) as usize],
            self.hour,
            self.task
        )
    }
}

fn validate(entries: &[Entry]) -> bilibi_module_registry::Result<()> {
    for entry in entries {
        let job = entry.get::<ReadyJob>()?;
        if !(1..=7).contains(&job.weekday)
            || !(0..=23).contains(&job.hour)
            || !crate::text(job.title, 80)
            || !crate::text(job.task, 200)
            || job.task.contains(['\n', '\r'])
            || job.task.ends_with(['.', '!', '?'])
        {
            return Err(RegistryError::Contribution(format!(
                "Invalid ready-made job {}",
                entry.id
            )));
        }
    }
    Ok(())
}

inventory::submit! { Consumer::new::<ReadyJob>(READY_JOBS, "base/agent_api", validate) }
