//! Looking at the advisory lock of a supervisor from outside, and at its place.
//!
//! The process broker shares the lock, so after a supervisor was killed the
//! lock is freed only once its broker has ended the service. A free lock
//! therefore means that no service process is left that the broker owned.
//!
//! The lock itself is probed rather than PID files or socket presence. A probe
//! takes a shared lock, so two probes never mistake each other for a
//! supervisor, and gives it back at once; no runtime entry is created or
//! removed. The lock belongs to an open file, not to a path: a client that
//! opened it before it asked a supervisor to end can follow that supervisor
//! even when its directory is moved away meanwhile.

use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

use super::{
    SUPERVISOR_LOCK_NAME, validate_lock_identity, validate_root, validate_service_directory,
    validate_service_path,
};

/// The lock file of one service directory, opened to follow its supervisor.
#[derive(Debug)]
pub struct SupervisorLock {
    directory: PathBuf,
    file: File,
}

impl SupervisorLock {
    /// Open the lock file of a validated service directory without locking it.
    /// `None` means that no supervisor ever ran there.
    ///
    /// # Errors
    ///
    /// Returns an error for an unsafe root, service, or lock entry.
    pub fn open(directory: &Path) -> io::Result<Option<Self>> {
        let (root, _name) = validate_service_path(directory)?;
        let root_metadata = validate_root(root)?;
        let directory_metadata = match fs::symlink_metadata(directory) {
            Ok(_) => validate_service_directory(directory, &root_metadata)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let path = directory.join(SUPERVISOR_LOCK_NAME);
        let mut options = OpenOptions::new();
        options
            .read(true)
            .write(true)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        validate_lock_identity(&path, &file, &directory_metadata)?;
        Ok(Some(Self {
            directory: directory.to_owned(),
            file,
        }))
    }

    /// Whether a supervisor or its broker holds the lock.
    ///
    /// # Errors
    ///
    /// Returns a lock I/O failure.
    pub fn is_held(&self) -> io::Result<bool> {
        match self.file.try_lock_shared() {
            Ok(()) => self.file.unlock().map(|()| false),
            Err(TryLockError::WouldBlock) => Ok(true),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// Whether this is still the lock file at the path of the directory, which
    /// the next supervisor there takes.
    ///
    /// # Errors
    ///
    /// Returns a lookup failure, which says nothing about the lock.
    pub fn is_in_place(&self) -> io::Result<bool> {
        is_in_place(&self.directory, &self.file)
    }
}

/// Report whether a validated service directory still has a live lock owner.
///
/// # Errors
///
/// Returns an error for an unsafe root/service/lock entry or lock I/O failure.
pub fn supervisor_is_active(directory: &Path) -> io::Result<bool> {
    SupervisorLock::open(directory)?.map_or(Ok(false), |lock| lock.is_held())
}

/// Whether `directory` is still a real path that leads to the open `lock`.
///
/// When the directory, or any directory above it, was removed or moved, no
/// client reaches the supervisor any more and its lock keeps no second one
/// away. A symbolic link left in place of a moved one changes nothing: clients
/// refuse it. The lock is compared through its open file, whose inode cannot be
/// used again while it is open.
///
/// # Errors
///
/// Returns any other lookup failure, which says nothing about the lock.
pub(super) fn is_in_place(directory: &Path, lock: &File) -> io::Result<bool> {
    let held = lock.metadata()?;
    let found = fs::canonicalize(directory).and_then(|path| {
        if path == directory {
            fs::symlink_metadata(directory.join(SUPERVISOR_LOCK_NAME)).map(Some)
        } else {
            Ok(None)
        }
    });
    match found {
        Ok(found) => {
            Ok(found.is_some_and(|found| (found.dev(), found.ino()) == (held.dev(), held.ino())))
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}
