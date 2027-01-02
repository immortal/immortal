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
    collections::BTreeMap,
    error::Error,
    fmt::{self, Display, Formatter},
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

use crate::service_name::is_safe_service_name;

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
    _lock: File,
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
            _lock: lock,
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

/// One permission-validated runtime service endpoint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeService {
    /// Safe service name.
    pub name: String,
    /// Canonical service runtime directory.
    pub directory: PathBuf,
    /// Unix control socket.
    pub socket: PathBuf,
    /// UID owning both directory and socket.
    pub owner_uid: u32,
}

/// Isolated malformed entry ignored during discovery.
#[derive(Debug)]
pub struct DiscoveryProblem {
    /// Entry involved in the problem.
    pub path: PathBuf,
    /// Stable problem category.
    pub kind: DiscoveryProblemKind,
}

/// Stable malformed runtime-entry category.
#[derive(Debug)]
pub enum DiscoveryProblemKind {
    /// Entry name cannot safely identify a service.
    UnsafeName,
    /// Entry or socket is a symbolic link.
    Symlink,
    /// Entry is not a directory or endpoint is not a socket.
    WrongType,
    /// Directory or socket permissions permit unsafe mutation/access.
    UnsafePermissions,
    /// Runtime root, service directory, and socket owners disagree.
    OwnerMismatch,
    /// Metadata inspection failed.
    Io(io::Error),
    /// Service count exceeded [`MAX_RUNTIME_SERVICES`].
    ServiceLimit,
}

impl Display for DiscoveryProblemKind {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsafeName => formatter.write_str("its name cannot be a service name"),
            Self::Symlink => formatter.write_str("it is a symbolic link"),
            Self::WrongType => {
                formatter.write_str("it is not a directory, or its control endpoint not a socket")
            }
            Self::UnsafePermissions => {
                formatter.write_str("its permissions let other users change or reach it")
            }
            Self::OwnerMismatch => {
                formatter.write_str("the root, the directory, and the socket differ in owner")
            }
            Self::Io(error) => write!(formatter, "it cannot be inspected: {error}"),
            Self::ServiceLimit => write!(
                formatter,
                "more than {MAX_RUNTIME_SERVICES} services are present"
            ),
        }
    }
}

/// Complete read-only discovery result.
#[derive(Debug, Default)]
pub struct DiscoveryResult {
    /// Valid endpoints keyed by service name.
    pub services: BTreeMap<String, RuntimeService>,
    /// Malformed entries ignored without mutation.
    pub problems: Vec<DiscoveryProblem>,
}

/// Runtime root itself is absent or unsafe.
#[derive(Debug)]
pub struct RuntimeRootError(io::Error);

impl Display for RuntimeRootError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid runtime root: {}", self.0)
    }
}

impl Error for RuntimeRootError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(&self.0)
    }
}

/// Discover safe top-level `SERVICE/immortal.sock` endpoints without mutation.
///
/// A service directory without a socket is what a halted supervisor leaves
/// behind, so it is passed over rather than reported as a problem.
///
/// # Errors
///
/// Returns an error when the runtime root is noncanonical, a symlink, not a
/// directory, writable by group/other, or cannot be read.
pub fn discover(root: &Path) -> Result<DiscoveryResult, RuntimeRootError> {
    discover_with_owner(root, None)
}

/// Discover only endpoints whose supervisor is alive.
///
/// A supervisor that was killed leaves its socket behind, and [`discover`]
/// lists it, which is right for reporting but not for deciding whether a
/// service still has to be launched. An entry whose lock cannot be examined is
/// kept, so that using it reports the problem.
///
/// # Errors
///
/// Returns the same errors as [`discover`].
pub fn discover_live(root: &Path) -> Result<DiscoveryResult, RuntimeRootError> {
    let mut discovery = discover(root)?;
    discovery
        .services
        .retain(|_, service| supervisor_is_active(&service.directory).unwrap_or(true));
    Ok(discovery)
}

/// Discover endpoints below a root owned by the effective user.
///
/// This adds a root-owner check to [`discover`], preventing a forged `HOME`
/// from redirecting automatic user discovery into another account's tree.
///
/// # Errors
///
/// Returns the same errors as [`discover`] and rejects roots whose owner does
/// not match the effective UID.
pub fn discover_user(root: &Path) -> Result<DiscoveryResult, RuntimeRootError> {
    discover_with_owner(root, Some(Uid::effective().as_raw()))
}

fn discover_with_owner(
    root: &Path,
    expected_owner: Option<u32>,
) -> Result<DiscoveryResult, RuntimeRootError> {
    let root_metadata = validate_root(root).map_err(RuntimeRootError)?;
    if expected_owner.is_some_and(|owner| root_metadata.uid() != owner) {
        return Err(RuntimeRootError(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "user runtime root owner differs from the effective user",
        )));
    }
    let entries = fs::read_dir(root).map_err(RuntimeRootError)?;
    let mut result = DiscoveryResult::default();

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                result.problems.push(DiscoveryProblem {
                    path: root.to_owned(),
                    kind: DiscoveryProblemKind::Io(error),
                });
                continue;
            }
        };
        if result.services.len() >= MAX_RUNTIME_SERVICES {
            result.problems.push(DiscoveryProblem {
                path: entry.path(),
                kind: DiscoveryProblemKind::ServiceLimit,
            });
            continue;
        }
        inspect_entry(&entry.path(), &root_metadata, &mut result);
    }
    Ok(result)
}

/// Report whether a validated service directory still has a live lock owner.
///
/// The process broker shares the lock, so after a supervisor was killed the lock
/// is freed only once its broker has ended the service. An inactive directory
/// therefore has no service process left that the broker owned.
///
/// This probes the advisory lock itself rather than PID files or socket
/// presence. The probe takes a shared lock, so two probes never mistake each
/// other for a supervisor, and dropping the local handle undoes it at once; no
/// runtime entry is created or removed.
///
/// # Errors
///
/// Returns an error for an unsafe root/service/lock entry or lock I/O failure.
pub fn supervisor_is_active(directory: &Path) -> io::Result<bool> {
    let (root, _name) = validate_service_path(directory)?;
    let root_metadata = validate_root(root)?;
    let directory_metadata = match fs::symlink_metadata(directory) {
        Ok(_) => validate_service_directory(directory, &root_metadata)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let path = directory.join(SUPERVISOR_LOCK_NAME);
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    let lock = match options.open(&path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    validate_lock_identity(&path, &lock, &directory_metadata)?;
    match lock.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn validate_root(root: &Path) -> io::Result<Metadata> {
    if !root.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "runtime root must be absolute",
        ));
    }
    let canonical = fs::canonicalize(root)
        .map_err(|error| io::Error::new(error.kind(), format!("{}: {error}", root.display())))?;
    if canonical != root {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "runtime root must be canonical and contain no symlink",
        ));
    }
    let metadata = fs::symlink_metadata(root)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "runtime root must be a real directory",
        ));
    }
    if metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "runtime root must not be group or world writable",
        ));
    }
    Ok(metadata)
}

fn inspect_entry(path: &Path, root: &Metadata, result: &mut DiscoveryResult) {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        problem(result, path, DiscoveryProblemKind::UnsafeName);
        return;
    };
    if name.starts_with('.') {
        return;
    }
    if !is_safe_service_name(name) {
        problem(result, path, DiscoveryProblemKind::UnsafeName);
        return;
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            problem(result, path, DiscoveryProblemKind::Io(error));
            return;
        }
    };
    if metadata.file_type().is_symlink() {
        problem(result, path, DiscoveryProblemKind::Symlink);
        return;
    }
    if !metadata.is_dir() {
        problem(result, path, DiscoveryProblemKind::WrongType);
        return;
    }
    if metadata.mode() & 0o077 != 0 {
        problem(result, path, DiscoveryProblemKind::UnsafePermissions);
        return;
    }
    if metadata.uid() != root.uid() {
        problem(result, path, DiscoveryProblemKind::OwnerMismatch);
        return;
    }

    let socket = path.join(CONTROL_SOCKET_NAME);
    let socket_metadata = match fs::symlink_metadata(&socket) {
        Ok(metadata) => metadata,
        // A halted supervisor leaves its directory and lock behind, so a
        // directory without a socket is a stopped service, not a fault.
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => {
            problem(result, &socket, DiscoveryProblemKind::Io(error));
            return;
        }
    };
    if socket_metadata.file_type().is_symlink() {
        problem(result, &socket, DiscoveryProblemKind::Symlink);
        return;
    }
    if !socket_metadata.file_type().is_socket() {
        problem(result, &socket, DiscoveryProblemKind::WrongType);
        return;
    }
    if socket_metadata.mode() & 0o777 != 0o600 {
        problem(result, &socket, DiscoveryProblemKind::UnsafePermissions);
        return;
    }
    if socket_metadata.uid() != metadata.uid() {
        problem(result, &socket, DiscoveryProblemKind::OwnerMismatch);
        return;
    }
    result.services.insert(
        name.to_owned(),
        RuntimeService {
            name: name.to_owned(),
            directory: path.to_owned(),
            socket,
            owner_uid: metadata.uid(),
        },
    );
}

fn problem(result: &mut DiscoveryResult, path: &Path, kind: DiscoveryProblemKind) {
    result.problems.push(DiscoveryProblem {
        path: path.to_owned(),
        kind,
    });
}

#[cfg(test)]
mod tests;
