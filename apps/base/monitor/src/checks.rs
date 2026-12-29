//! The problems Base itself can see.
use crate::{Check, CheckFuture, Problem, DISK_FREE_PERCENT, JOB_WAIT_MINUTES};
use bilibi_database::{Db, Error, Result};
use bilibi_mail::Mailer;
use bilibi_settings::Settings;
use std::{ffi::CString, path::Path, sync::Arc};

/// Capacity of one file system, in bytes. `free` is what an unprivileged
/// program may still write.
#[derive(Clone, Copy, Debug)]
pub struct DiskSpace {
    pub free: u64,
    pub total: u64,
}

/// The file system holding `path`, or `None` when the system will not say.
#[expect(
    unsafe_code,
    reason = "the standard library has no filesystem capacity call"
)]
pub fn disk_space(path: &Path) -> Option<DiskSpace> {
    let path = CString::new(path.as_os_str().as_encoded_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: the path is NUL-terminated and `stat` is only read after the call
    // reports success, which means it was fully written.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    let unit = stat.f_frsize as u128;
    let size = |blocks: u128| u64::try_from(blocks * unit).ok();
    Some(DiskSpace {
        free: size(stat.f_bavail as u128)?,
        total: size(stat.f_blocks as u128)?,
    })
}

async fn number(settings: &Settings, db: &Db, key: &str) -> Result<i64> {
    let client = db.get().await?;
    settings
        .get_global(&**client, key)
        .await
        .map_err(|_| Error::Internal)?
        .as_i64()
        .ok_or(Error::Internal)
}

/// The data folder the service works in, and the system disk, which holds the
/// database on a server set up by the installer.
pub(crate) struct Disk(pub Arc<Settings>);
/// An open disk problem is fixed only with this much more than the threshold,
/// so a disk hovering at the line does not mail again and again.
const DISK_SPARE: u64 = 2;
impl Check for Disk {
    fn check<'a>(&'a self, db: &'a mut Db, open: bool) -> CheckFuture<'a> {
        Box::pin(async move {
            let mut wanted = u64::try_from(number(&self.0, db, DISK_FREE_PERCENT).await?)
                .map_err(|_| Error::Internal)?;
            if open {
                wanted += DISK_SPARE;
            }
            let percent = tokio::task::spawn_blocking(|| {
                [Path::new("."), Path::new("/")]
                    .into_iter()
                    .filter_map(disk_space)
                    .filter(|disk| disk.total > 0)
                    .map(|disk| u128::from(disk.free) * 100 / u128::from(disk.total))
                    .min()
            })
            .await
            .map_err(|_| Error::Internal)?
            .ok_or(Error::Internal)?;
            Ok((percent < u128::from(wanted)).then(|| Problem {
                title: "The server disk is almost full".into(),
                body: format!(
                    "Only {percent}% is free. Delete what you no longer need or add disk space."
                ),
            }))
        })
    }
}

pub(crate) struct Jobs(pub Arc<Settings>);
impl Check for Jobs {
    fn check<'a>(&'a self, db: &'a mut Db, _open: bool) -> CheckFuture<'a> {
        Box::pin(async move {
            let minutes = i32::try_from(number(&self.0, db, JOB_WAIT_MINUTES).await?)
                .map_err(|_| Error::Internal)?;
            let client = db.get().await?;
            let waiting = bilibi_queue::overdue(&**client, minutes).await?;
            Ok((waiting > 0).then(|| Problem {
                title: "Background jobs are stuck".into(),
                body: format!(
                    "{waiting} {} waited more than {minutes} minutes. Restart Bilibi if this does not clear.",
                    if waiting == 1 { "job has" } else { "jobs have" }
                ),
            }))
        })
    }
}

pub(crate) struct Email(pub Arc<Mailer>);
impl Check for Email {
    fn check<'a>(&'a self, db: &'a mut Db, _open: bool) -> CheckFuture<'a> {
        Box::pin(async move {
            let why = match self.0.ready(db).await {
                Err(bilibi_mail::Error::Config(_)) => "No outgoing mail server is set up.",
                _ => {
                    db.release();
                    match self.0.probe().await {
                        Ok(()) => return Ok(None),
                        Err(error) => {
                            bilibi_module_registry::server_log!(
                                Warning,
                                "warning: the mail server check failed" => "warning: the mail server check failed: {error}",
                                detail: bilibi_module_registry::log_detail(&error.to_string())
                            );
                            "The mail server is not accepting messages from Bilibi."
                        }
                    }
                }
            };
            Ok(Some(Problem {
                title: "Bilibi cannot send email".into(),
                body: format!("{why} Check the mail settings on the server."),
            }))
        })
    }
}
