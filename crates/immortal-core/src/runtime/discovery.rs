//! Read-only listing of the services below a runtime root.
//!
//! Nothing is created, repaired, or removed here. An entry that is unsafe or
//! malformed is reported as a problem of its own and never hides the others;
//! only an unusable root fails the whole listing.

use std::{
    collections::BTreeMap,
    error::Error,
    fmt::{self, Display, Formatter},
    fs::{self, Metadata},
    io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};

use nix::unistd::Uid;

use super::{CONTROL_SOCKET_NAME, MAX_RUNTIME_SERVICES, supervisor_lock::supervisor_is_active};
use crate::service_name::is_safe_service_name;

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

pub(super) fn discover_with_owner(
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

pub(super) fn validate_root(root: &Path) -> io::Result<Metadata> {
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
