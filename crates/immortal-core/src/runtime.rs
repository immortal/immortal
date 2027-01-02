//! Runtime-root preparation, exclusive service ownership, and safe discovery.
//!
//! Direct and config launches first resolve a bounded service identity, then
//! prepare the effective user's owner-only root before daemonization. Execution
//! acquires the service lock before removing a proven stale socket and retains
//! that ownership through broker cleanup. Control and reconciliation perform
//! read-only bounded discovery through the same canonical-path, ownership,
//! permission, and no-symlink contract; malformed entries are isolated rather
//! than mutated.

use std::{
    fs::{self, DirBuilder, File, Metadata, OpenOptions, TryLockError},
    io,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use nix::unistd::{Uid, User};

use self::discovery::validate_root;
pub use self::discovery::{
    DiscoveryProblem, DiscoveryProblemKind, DiscoveryResult, RuntimeRootError, RuntimeService,
    discover, discover_live, discover_user,
};
use self::supervisor_lock::is_in_place;
pub use self::supervisor_lock::{SupervisorLock, supervisor_is_active};
use crate::service_name::is_safe_service_name;

mod discovery;
mod supervisor_lock;

/// Control socket filename inside each service runtime directory.
pub const CONTROL_SOCKET_NAME: &str = "immortal.sock";
/// Advisory supervisor lock held for the complete runtime-directory lifetime.
pub const SUPERVISOR_LOCK_NAME: &str = "supervisor.lock";
/// Maximum safely discoverable services in one runtime root.
pub const MAX_RUNTIME_SERVICES: usize = 4096;
/// Portable maximum pathname bytes for a Unix control socket, excluding NUL.
pub const MAX_CONTROL_SOCKET_PATH_BYTES: usize = 103;

/// How long a start waits for a lock that a probe may be holding.
const LOCK_PROBE_ALLOWANCE: Duration = Duration::from_millis(50);

#[cfg(target_os = "linux")]
const SYSTEM_RUNTIME_ROOT: &str = "/run/immortal";
#[cfg(target_os = "freebsd")]
const SYSTEM_RUNTIME_ROOT: &str = "/var/run/immortal";
// launchd has no pre-start hook, so a macOS system root has to survive reboot
// rather than be recreated by the job which uses it. `/var` is a symlink there,
// and runtime roots must be canonical, so this names the real directory.
#[cfg(target_os = "macos")]
const SYSTEM_RUNTIME_ROOT: &str = "/private/var/db/immortal/run";

/// Return the platform system-supervisor discovery root.
#[must_use]
pub fn system_runtime_root() -> &'static Path {
    Path::new(SYSTEM_RUNTIME_ROOT)
}

/// Resolve the effective user's portable supervisor discovery root.
///
/// An absolute nonempty `HOME` is preferred. If it is unavailable, the
/// effective account database entry supplies the home directory. Existing home
/// aliases are canonicalized before `.immortal` is appended. The resolved home
/// must belong to the effective UID and not be group/world writable, while the
/// runtime root entry itself remains subject to the no-symlink contract.
///
/// # Errors
///
/// Returns an error when neither source provides an absolute, canonicalizable,
/// effective-UID-owned home directory with safe write permissions.
///
/// A `HOME` owned by another user is not this user's home: `sudo` on macOS
/// keeps the caller's. It is skipped like a relative one, and the account
/// database decides, so nothing is ever read or created below it.
pub fn user_runtime_root() -> io::Result<PathBuf> {
    if let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) {
        let home = PathBuf::from(home);
        if home.is_absolute() && !owned_by_another_user(&home, Uid::effective().as_raw()) {
            return runtime_root_from_home(&home);
        }
    }
    let user = User::from_uid(Uid::effective())?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "effective user has no account database entry",
        )
    })?;
    if !user.dir.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "effective user home directory is not absolute",
        ));
    }
    runtime_root_from_home(&user.dir)
}

/// Whether `home` exists and belongs to a user other than `expected_owner`.
fn owned_by_another_user(home: &Path, expected_owner: u32) -> bool {
    fs::metadata(home).is_ok_and(|metadata| metadata.uid() != expected_owner)
}

fn runtime_root_from_home(home: &Path) -> io::Result<PathBuf> {
    runtime_root_from_home_for_owner(home, Uid::effective().as_raw())
}

fn runtime_root_from_home_for_owner(home: &Path, expected_owner: u32) -> io::Result<PathBuf> {
    let home = fs::canonicalize(home).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("home directory `{}`: {error}", home.display()),
        )
    })?;
    let metadata = fs::symlink_metadata(&home)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "effective user home must be a directory",
        ));
    }
    if metadata.uid() != expected_owner {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "effective user home owner differs from the effective user",
        ));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "effective user home must not be group or world writable",
        ));
    }
    Ok(home.join(".immortal"))
}

/// Prepare the effective user's runtime root and resolve one service directory.
///
/// The `$HOME/.immortal` root is created with mode `0700` when absent. Existing
/// roots must be canonical real directories owned by the effective UID with
/// exactly that mode. The returned service path is not created until runtime
/// ownership is acquired.
///
/// # Errors
///
/// Returns an error for an unsafe service name or control-socket pathname,
/// unavailable or untrusted home directory, symlinked or noncanonical root,
/// ownership or mode mismatch, or creation failure.
pub fn prepare_user_service_directory(service_name: &str) -> io::Result<PathBuf> {
    let root = user_runtime_root()?;
    prepare_user_service_directory_at(&root, service_name)
}

fn prepare_user_service_directory_at(root: &Path, service_name: &str) -> io::Result<PathBuf> {
    if !is_safe_service_name(service_name) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "unsafe service name",
        ));
    }
    let directory = root.join(service_name);
    validate_control_socket_path(&directory)?;
    create_user_runtime_root(root)?;
    Ok(directory)
}

fn create_user_runtime_root(root: &Path) -> io::Result<()> {
    if !root.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "user runtime root must be absolute",
        ));
    }
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    match builder.create(root) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = validate_root(root)?;
    if metadata.uid() != Uid::effective().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "user runtime root owner differs from the effective user",
        ));
    }
    if metadata.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "user runtime root mode must be 0700",
        ));
    }
    Ok(())
}

/// Exclusive ownership of one service runtime directory.
#[derive(Debug)]
pub struct RuntimeOwner {
    directory: PathBuf,
    socket: PathBuf,
    lock: File,
}

impl RuntimeOwner {
    /// Acquire one safe service directory and its nonblocking advisory lock.
    ///
    /// The parent runtime root must already exist and satisfy discovery policy.
    /// The service directory is created with mode `0700` when absent. A stale
    /// socket is removed only after the lock is held and only when it is an
    /// owner-matching mode-`0600` Unix socket.
    ///
    /// # Errors
    ///
    /// Returns an error for unsafe or non-portable socket paths, ownership/mode
    /// mismatches, another live lock holder, or stale entries which cannot be
    /// proven safe to remove.
    pub fn acquire(directory: &Path) -> io::Result<Self> {
        let (root, _name) = validate_service_path(directory)?;
        validate_control_socket_path(directory)?;
        let root_metadata = validate_root(root)?;
        create_service_directory(directory)?;
        let directory_metadata = validate_service_directory(directory, &root_metadata)?;
        let lock = acquire_lock(directory, &directory_metadata)?;
        let socket = directory.join(CONTROL_SOCKET_NAME);
        remove_owned_stale_socket(&socket, &directory_metadata)?;
        Ok(Self {
            directory: directory.to_owned(),
            socket,
            lock,
        })
    }

    /// Canonical service directory held by this owner.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Control socket path made safe for a new listener.
    #[must_use]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Whether the service directory still has its path, with the held lock in it.
    ///
    /// # Errors
    ///
    /// Returns a lookup failure, which says nothing about the directory.
    pub(crate) fn is_in_place(&self) -> io::Result<bool> {
        is_in_place(&self.directory, &self.lock)
    }
}

/// Bytes of the control socket path a service directory would need.
pub(crate) fn control_socket_path_bytes(directory: &Path) -> usize {
    directory
        .join(CONTROL_SOCKET_NAME)
        .as_os_str()
        .as_bytes()
        .len()
}

fn validate_control_socket_path(directory: &Path) -> io::Result<()> {
    let length = control_socket_path_bytes(directory);
    if length > MAX_CONTROL_SOCKET_PATH_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "control socket path is {length} bytes; portable maximum is {MAX_CONTROL_SOCKET_PATH_BYTES}"
            ),
        ));
    }
    Ok(())
}

fn validate_service_path(directory: &Path) -> io::Result<(&Path, &str)> {
    if !directory.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "service runtime directory must be absolute",
        ));
    }
    let root = directory.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "service runtime directory has no parent root",
        )
    })?;
    let name = directory
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| is_safe_service_name(name))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "unsafe service name"))?;
    Ok((root, name))
}

fn create_service_directory(directory: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.mode(0o700);
    match builder.create(directory) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn validate_service_directory(directory: &Path, root: &Metadata) -> io::Result<Metadata> {
    if fs::canonicalize(directory)? != directory {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "service runtime directory must be canonical and contain no symlink",
        ));
    }
    let metadata = fs::symlink_metadata(directory)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "service runtime path must be a real directory",
        ));
    }
    if metadata.mode() & 0o777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "service runtime directory mode must be 0700",
        ));
    }
    if metadata.uid() != root.uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "runtime root and service directory owners differ",
        ));
    }
    Ok(metadata)
}

fn acquire_lock(directory: &Path, owner: &Metadata) -> io::Result<File> {
    let path = directory.join(SUPERVISOR_LOCK_NAME);
    validate_lock_path_before_open(&path, owner)?;
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    let lock = options.open(&path)?;
    lock.set_permissions(fs::Permissions::from_mode(0o600))?;
    validate_lock_identity(&path, &lock, owner)?;
    match lock_within(&lock, LOCK_PROBE_ALLOWANCE) {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "a supervisor already runs in {}; use immortalctl to control or halt it",
                    directory.display()
                ),
            ));
        }
        Err(TryLockError::Error(error)) => return Err(error),
    }
    validate_lock_identity(&path, &lock, owner)?;
    Ok(lock)
}

/// Take the lock, outlasting a probe by [`supervisor_is_active`], which holds
/// a free lock for an instant and must not make a start fail.
fn lock_within(lock: &File, allowance: Duration) -> Result<(), TryLockError> {
    let deadline = Instant::now() + allowance;
    loop {
        match lock.try_lock() {
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(5));
            }
            outcome => return outcome,
        }
    }
}

fn validate_lock_path_before_open(path: &Path, owner: &Metadata) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata)
            if !metadata.file_type().is_symlink()
                && metadata.is_file()
                && metadata.uid() == owner.uid() =>
        {
            Ok(())
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe existing supervisor lock file",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn validate_lock_identity(path: &Path, lock: &File, owner: &Metadata) -> io::Result<()> {
    let path_metadata = fs::symlink_metadata(path)?;
    let file_metadata = lock.metadata()?;
    if path_metadata.file_type().is_symlink()
        || !path_metadata.is_file()
        || path_metadata.uid() != owner.uid()
        || path_metadata.mode() & 0o777 != 0o600
        || path_metadata.dev() != file_metadata.dev()
        || path_metadata.ino() != file_metadata.ino()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe supervisor lock file",
        ));
    }
    Ok(())
}

fn remove_owned_stale_socket(socket: &Path, owner: &Metadata) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(socket) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink()
        || !metadata.file_type().is_socket()
        || metadata.uid() != owner.uid()
        || metadata.mode() & 0o777 != 0o600
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to remove an unsafe stale control endpoint",
        ));
    }
    fs::remove_file(socket)
}

#[cfg(test)]
mod tests;
