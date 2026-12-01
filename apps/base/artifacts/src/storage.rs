//! Bounded private filesystem I/O run outside database checkouts via
//! `spawn_blocking`. Large writes stage into a private per-attempt file and
//! sync its bytes off-connection; publication links the staged file into its
//! immutable UUID path inside the locked publication transaction via `linkat`
//! (non-following, non-overwriting), so a paused or cancelled writer can never
//! recreate a purged path.
use crate::{digest, Error, Result};
use std::{
    ffi::CString,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        io::{AsRawFd, FromRawFd},
    },
    path::{Component, Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub(crate) const MAX_BYTES: usize = 536_870_912;

/// Run blocking filesystem/digest work on Tokio's blocking pool.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| Error::Storage(std::io::Error::other("storage worker stopped")))?
}

/// Marks a staging write cancelled if the caller future is dropped while the
/// blocking thread is still writing or syncing bytes.
struct CancelOnDrop {
    flag: Arc<AtomicBool>,
    armed: bool,
}
impl CancelOnDrop {
    fn new(flag: Arc<AtomicBool>) -> Self {
        Self { flag, armed: true }
    }
    fn disarm(mut self) {
        self.armed = false;
    }
}
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.flag.store(true, Ordering::Release);
        }
    }
}

/// Synced private bytes staged inside a validated storage root, ready to be
/// linked atomically into `<root>/<id>` while the publication transaction
/// holds `FOR UPDATE` on the reservation row.
pub(crate) struct StagedWrite {
    dir: File,
    root: String,
    staging_name: CString,
    final_name: CString,
    published: bool,
    cleaned: bool,
}
impl Drop for StagedWrite {
    fn drop(&mut self) {
        if !self.cleaned {
            let _ = unlink_at(&self.dir, &self.staging_name);
        }
    }
}

/// The built-in default under the instance's data folder: the only root this
/// module ever creates.
pub(crate) fn default_root() -> Result<String> {
    let instance = match std::env::var_os("BILIBI_INSTANCE_DIR") {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        Some(_) => return Err(Error::UnsafeRoot),
        None => std::env::current_dir()?,
    };
    if !instance.is_absolute() {
        return Err(Error::UnsafeRoot);
    }
    instance
        .join("data/artifacts")
        .into_os_string()
        .into_string()
        .map_err(|_| Error::UnsafeRoot)
}

/// Only a new document may create folders, and only for the built-in default. An
/// operator's own root that is missing is refused, so reads and cleanup never
/// conceal a missing volume by creating an empty replacement.
pub(crate) fn prepare_root_sync(root: &str) -> Result<()> {
    let path = Path::new(root);
    if default_root().is_ok_and(|default| default == root) {
        let data = path.parent().ok_or(Error::UnsafeRoot)?;
        for dir in [data, path] {
            match fs::DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
    } else if path.is_absolute()
        && fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return Err(Error::MissingRoot(root.to_owned()));
    }
    validate_root(root)
}

pub(crate) async fn prepare_root(root: String) -> Result<()> {
    blocking(move || prepare_root_sync(&root)).await
}

pub(crate) async fn prepare_and_hash(root: String, bytes: Arc<[u8]>) -> Result<String> {
    blocking(move || {
        prepare_root_sync(&root)?;
        Ok(digest(&bytes))
    })
    .await
}

pub(crate) fn validate_root(root: &str) -> Result<()> {
    let path = Path::new(root);
    if root == "/" || !path.is_absolute() || root.len() > 4096 {
        return Err(Error::UnsafeRoot);
    }
    let mut current = PathBuf::new();
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(name)
                if !["public", "static", "assets"].iter().any(|p| name == *p) => {}
            _ => return Err(Error::UnsafeRoot),
        }
        current.push(part);
        if !fs::symlink_metadata(&current).is_ok_and(|stat| stat.is_dir()) {
            return Err(Error::UnsafeRoot);
        }
    }
    if root != current.to_string_lossy()
        || !fs::symlink_metadata(path).is_ok_and(|stat| stat.mode() & 0o777 == 0o700)
    {
        return Err(Error::UnsafeRoot);
    }
    Ok(())
}

fn validate_id(id: &str) -> Result<()> {
    let uuid = uuid::Uuid::parse_str(id).map_err(|_| Error::Invalid)?;
    if uuid.to_string() != id || uuid.get_version_num() != 4 {
        return Err(Error::Invalid);
    }
    Ok(())
}

fn path(root: &str, id: &str) -> Result<PathBuf> {
    validate_root(root)?;
    validate_id(id)?;
    Ok(Path::new(root).join(id))
}

fn open_validated_root_dir(root: &str) -> Result<File> {
    validate_root(root)?;
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(root)?;
    check_dir_mode(&dir)?;
    Ok(dir)
}

fn check_dir_mode(dir: &File) -> Result<()> {
    let stat = dir.metadata()?;
    if !stat.is_dir() || (stat.mode() & 0o777) != 0o700 {
        return Err(Error::UnsafeRoot);
    }
    Ok(())
}

fn sync_root(root: &str) -> Result<()> {
    File::open(root)?.sync_all()?;
    Ok(())
}

#[expect(
    unsafe_code,
    reason = "the standard library has no directory-fd-relative exclusive openat"
)]
fn create_at(dir: &File, name: &CString) -> Result<File> {
    // SAFETY: dir is an open directory fd and name is a NUL-terminated single-component name.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::mode_t,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: openat just created fd and nothing else owns it.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[expect(
    unsafe_code,
    reason = "the standard library has no directory-fd-relative non-following linkat"
)]
fn link_at(dir: &File, from: &CString, to: &CString) -> Result<()> {
    // SAFETY: dir is an open directory fd; from and to are NUL-terminated names in dir.
    let rc = unsafe {
        libc::linkat(
            dir.as_raw_fd(),
            from.as_ptr(),
            dir.as_raw_fd(),
            to.as_ptr(),
            0,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

#[expect(
    unsafe_code,
    reason = "the standard library has no directory-fd-relative unlinkat"
)]
fn unlink_at(dir: &File, name: &CString) -> Result<()> {
    // SAFETY: dir is an open directory fd and name is a NUL-terminated single-component name.
    let rc = unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(err.into());
        }
    }
    Ok(())
}

/// Write and fsync private bytes to a unique `.staging-<id>-<attempt>` file
/// inside the validated root directory, completely outside any DB checkout.
pub(crate) async fn stage_write(root: String, id: String, bytes: Arc<[u8]>) -> Result<StagedWrite> {
    let cancelled = Arc::new(AtomicBool::new(false));
    let guard = CancelOnDrop::new(Arc::clone(&cancelled));
    let staged = blocking(move || {
        validate_id(&id)?;
        let dir = open_validated_root_dir(&root)?;
        let attempt = uuid::Uuid::new_v4();
        let staging = format!(".staging-{id}-{attempt}");
        let staging_name = CString::new(staging.as_bytes()).map_err(|_| Error::Invalid)?;
        let final_name = CString::new(id.as_bytes()).map_err(|_| Error::Invalid)?;
        let mut file = create_at(&dir, &staging_name)?;
        let write_result = (|| -> Result<()> {
            file.write_all(&bytes)?;
            if cancelled.load(Ordering::Acquire) {
                return Err(Error::Storage(std::io::Error::other(
                    "storage write cancelled",
                )));
            }
            file.sync_all()?;
            if cancelled.load(Ordering::Acquire) {
                return Err(Error::Storage(std::io::Error::other(
                    "storage write cancelled",
                )));
            }
            Ok(())
        })();
        drop(file);
        if let Err(error) = write_result {
            let _ = unlink_at(&dir, &staging_name);
            return Err(error);
        }
        Ok(StagedWrite {
            dir,
            root,
            staging_name,
            final_name,
            published: false,
            cleaned: false,
        })
    })
    .await?;
    guard.disarm();
    Ok(staged)
}

/// Atomically publish a synced staged file into `<root>/<id>` while the
/// publication transaction holds `FOR UPDATE` on the reservation row.
/// Non-following and non-overwriting (`EEXIST` if `<id>` already exists).
pub(crate) fn publish_staged(staged: &mut StagedWrite, expected_root: &str) -> Result<()> {
    if staged.root != expected_root || staged.published || staged.cleaned {
        return Err(Error::Invalid);
    }
    check_dir_mode(&staged.dir)?;
    link_at(&staged.dir, &staged.staging_name, &staged.final_name)?;
    staged.published = true;
    Ok(())
}

/// Remove the temporary staging link off-connection and, after a committed
/// publication, fsync the root directory off-connection.
pub(crate) async fn finish_staged(mut staged: StagedWrite, sync_dir: bool) -> Result<()> {
    staged.cleaned = true;
    blocking(move || {
        unlink_at(&staged.dir, &staged.staging_name)?;
        if sync_dir {
            staged.dir.sync_all()?;
        }
        Ok(())
    })
    .await
}

fn read_sync(root: &str, id: &str, size: usize) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path(root, id)?)?;
    let stat = file.metadata()?;
    if !stat.is_file()
        || stat.mode() & 0o777 != 0o600
        || stat.len() != size as u64
        || size > MAX_BYTES
    {
        return Err(Error::Integrity);
    }
    let mut bytes = Vec::with_capacity(size);
    file.take(size as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() != size {
        return Err(Error::Integrity);
    }
    Ok(bytes)
}

pub(crate) async fn read_and_verify(
    root: String,
    id: String,
    size: usize,
    expected_sha256: String,
) -> Result<Vec<u8>> {
    blocking(move || {
        let bytes = read_sync(&root, &id, size)?;
        if digest(&bytes) != expected_sha256 {
            return Err(Error::Integrity);
        }
        Ok(bytes)
    })
    .await
}

pub(crate) async fn delete(root: String, id: String) -> Result<()> {
    blocking(move || {
        let target = path(&root, &id)?;
        match fs::symlink_metadata(&target) {
            Ok(stat) if stat.is_file() => fs::remove_file(&target)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(Error::CleanupPending),
        }
        // Clean any leftover staging files for this reservation (e.g. after a hard crash).
        let prefix = format!(".staging-{id}-");
        if let Ok(entries) = fs::read_dir(&root) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(&prefix))
                {
                    let entry_path = entry.path();
                    if fs::symlink_metadata(&entry_path).is_ok_and(|stat| stat.is_file()) {
                        let _ = fs::remove_file(&entry_path);
                    }
                }
            }
        }
        // Also sync a previously unlinked entry after an ambiguous DB commit.
        sync_root(&root)
    })
    .await
}

/// Succeeds only when no entry (not even a dangling link) remains at the path.
pub(crate) async fn absent(root: String, id: String) -> Result<()> {
    blocking(move || match fs::symlink_metadata(path(&root, &id)?) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
        Ok(_) => Err(Error::BytesPresent),
    })
    .await
}
