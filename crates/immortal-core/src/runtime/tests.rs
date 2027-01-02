//! Runtime root, discovery, and ownership tests.

use std::{
    error::Error,
    fs::{self, File},
    io,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    os::unix::net::UnixListener as StdUnixListener,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::Duration,
};

use tokio::net::UnixListener;

use super::{
    CONTROL_SOCKET_NAME, DiscoveryProblemKind, MAX_CONTROL_SOCKET_PATH_BYTES, RuntimeOwner,
    SUPERVISOR_LOCK_NAME, SupervisorLock, discover, discover_live, discover_user,
    discover_with_owner, lock_within, owned_by_another_user, prepare_user_service_directory_at,
    runtime_root_from_home, runtime_root_from_home_for_owner, supervisor_is_active,
    system_runtime_root,
};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

#[test]
fn platform_system_root_is_absolute_and_native() {
    assert!(system_runtime_root().is_absolute());
    #[cfg(target_os = "linux")]
    assert_eq!(system_runtime_root(), Path::new("/run/immortal"));
    #[cfg(target_os = "freebsd")]
    assert_eq!(system_runtime_root(), Path::new("/var/run/immortal"));
    // The shipped LaunchDaemon installs here, so automatic discovery has to
    // agree or a supported macOS install is invisible to immortalctl.
    #[cfg(target_os = "macos")]
    assert_eq!(
        system_runtime_root(),
        Path::new("/private/var/db/immortal/run")
    );
}

/// A default below a symlink, such as `/var` on macOS, is refused by every
/// command that uses it.
#[test]
fn platform_system_root_has_no_symlinked_ancestor() -> Result<(), Box<dyn Error>> {
    let existing = system_runtime_root()
        .ancestors()
        .find(|path| path.exists())
        .ok_or("no ancestor of the system runtime root exists")?;
    assert_eq!(fs::canonicalize(existing)?, existing);
    Ok(())
}

#[test]
fn prepares_owner_only_user_runtime_root_and_safe_service_path() -> Result<(), Box<dyn Error>> {
    let home = TestDirectory::new()?;
    let root = home.path().join(".immortal");
    let service = prepare_user_service_directory_at(&root, "sleep.30")?;
    assert_eq!(service, root.join("sleep.30"));
    let metadata = fs::symlink_metadata(&root)?;
    assert!(metadata.is_dir());
    assert_eq!(metadata.uid(), nix::unistd::Uid::effective().as_raw());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
    assert_eq!(
        prepare_user_service_directory_at(&root, "sleep.30")?,
        service
    );
    Ok(())
}

#[test]
fn user_runtime_root_canonicalizes_symlinked_home_ancestors() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new()?;
    let actual_parent = directory.path().join("actual");
    let actual_home = actual_parent.join("user");
    fs::create_dir(&actual_parent)?;
    fs::create_dir(&actual_home)?;
    fs::set_permissions(&actual_home, fs::Permissions::from_mode(0o700))?;
    let alias_parent = directory.path().join("home");
    symlink(&actual_parent, &alias_parent)?;

    assert_eq!(
        runtime_root_from_home(&alias_parent.join("user"))?,
        actual_home.join(".immortal")
    );
    Ok(())
}

#[test]
fn user_runtime_root_rejects_untrusted_home_directory() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new()?;
    let owner = fs::symlink_metadata(directory.path())?.uid();
    let mismatched = owner.checked_add(1).unwrap_or(owner.saturating_sub(1));
    let owner_error = runtime_root_from_home_for_owner(directory.path(), mismatched)
        .err()
        .ok_or("home owned by another UID was accepted")?;
    assert_eq!(owner_error.kind(), io::ErrorKind::PermissionDenied);

    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o777))?;
    let error = runtime_root_from_home(directory.path())
        .err()
        .ok_or("world-writable home directory was accepted")?;
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    Ok(())
}

#[test]
fn user_runtime_preparation_rejects_unsafe_names_and_roots() -> Result<(), Box<dyn Error>> {
    let home = TestDirectory::new()?;
    let root = home.path().join(".immortal");
    for name in ["", ".", "..", ".hidden", "bad/name", "bad name"] {
        let error = prepare_user_service_directory_at(&root, name)
            .err()
            .ok_or("unsafe service name was accepted")?;
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
    assert!(!root.exists());
    let long_name = "a".repeat(255);
    let path_error = prepare_user_service_directory_at(&root, &long_name)
        .err()
        .ok_or("overlong control socket path was accepted")?;
    assert_eq!(path_error.kind(), io::ErrorKind::InvalidInput);
    assert!(
        path_error
            .to_string()
            .contains(&MAX_CONTROL_SOCKET_PATH_BYTES.to_string())
    );
    assert!(!root.exists());

    fs::create_dir(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
    let mode_error = prepare_user_service_directory_at(&root, "api")
        .err()
        .ok_or("unsafe user runtime mode was accepted")?;
    assert_eq!(mode_error.kind(), io::ErrorKind::PermissionDenied);
    fs::remove_dir(&root)?;

    let target = home.path().join("runtime-target");
    fs::create_dir(&target)?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o700))?;
    symlink(&target, &root)?;
    let symlink_error = prepare_user_service_directory_at(&root, "api")
        .err()
        .ok_or("symlinked user runtime root was accepted")?;
    assert_eq!(symlink_error.kind(), io::ErrorKind::InvalidInput);
    Ok(())
}

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Result<Self, Box<dyn Error>> {
        let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = Path::new("/var/tmp").join(format!(
            "immortal-runtime-{}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(Self(fs::canonicalize(path)?))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ignored = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn discovers_only_permission_safe_owned_sockets() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new()?;
    let service = root.path().join("api");
    fs::create_dir(&service)?;
    fs::set_permissions(&service, fs::Permissions::from_mode(0o700))?;
    let socket = service.join("immortal.sock");
    let listener = UnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;

    let result = discover(root.path())?;
    let discovered = result.services.get("api").ok_or("api not discovered")?;
    assert_eq!(discovered.socket, socket);
    assert!(result.problems.is_empty());
    drop(listener);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn isolates_symlinks_wrong_modes_and_unrelated_entries() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new()?;
    fs::write(root.path().join("notes"), b"unrelated")?;
    let open = root.path().join("open");
    fs::create_dir(&open)?;
    fs::set_permissions(&open, fs::Permissions::from_mode(0o755))?;
    let linked = root.path().join("linked");
    symlink(&open, &linked)?;

    let result = discover(root.path())?;
    assert!(result.services.is_empty());
    assert!(
        result
            .problems
            .iter()
            .any(|problem| matches!(problem.kind, DiscoveryProblemKind::WrongType))
    );
    assert!(
        result
            .problems
            .iter()
            .any(|problem| matches!(problem.kind, DiscoveryProblemKind::UnsafePermissions))
    );
    assert!(
        result
            .problems
            .iter()
            .any(|problem| matches!(problem.kind, DiscoveryProblemKind::Symlink))
    );
    Ok(())
}

#[test]
fn rejects_relative_and_world_writable_roots() -> Result<(), Box<dyn Error>> {
    assert!(discover(Path::new("relative")).is_err());
    let root = TestDirectory::new()?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o777))?;
    assert!(discover(root.path()).is_err());
    Ok(())
}

#[test]
fn user_discovery_accepts_only_the_effective_users_root() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new()?;
    let result = discover_user(root.path())?;
    assert!(result.services.is_empty());
    assert!(result.problems.is_empty());
    let owner = fs::symlink_metadata(root.path())?.uid();
    let mismatched = owner.checked_add(1).unwrap_or(owner.saturating_sub(1));
    assert!(discover_with_owner(root.path(), Some(mismatched)).is_err());
    Ok(())
}

#[test]
fn runtime_owner_locks_before_removing_an_owned_stale_socket() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new()?;
    let service = root.path().join("api");
    let owner = RuntimeOwner::acquire(&service)?;
    assert!(supervisor_is_active(&service)?);
    assert_eq!(owner.directory(), service);
    assert_eq!(owner.socket(), service.join(CONTROL_SOCKET_NAME));
    assert_eq!(
        fs::symlink_metadata(&service)?.permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::symlink_metadata(service.join(SUPERVISOR_LOCK_NAME))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let stale = StdUnixListener::bind(owner.socket())?;
    fs::set_permissions(owner.socket(), fs::Permissions::from_mode(0o600))?;
    drop(stale);
    let locked_error = RuntimeOwner::acquire(&service)
        .err()
        .ok_or("a second runtime owner unexpectedly acquired the supervisor lock")?;
    assert_eq!(locked_error.kind(), io::ErrorKind::AlreadyExists);
    assert!(owner.socket().exists());

    drop(owner);
    assert!(!supervisor_is_active(&service)?);
    let replacement = RuntimeOwner::acquire(&service)?;
    assert!(!replacement.socket().exists());
    Ok(())
}

#[test]
fn runtime_owner_refuses_unsafe_lock_and_socket_entries() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new()?;
    let service = root.path().join("worker");
    fs::create_dir(&service)?;
    fs::set_permissions(&service, fs::Permissions::from_mode(0o700))?;
    let target = root.path().join("target");
    fs::write(&target, b"do not follow")?;
    symlink(&target, service.join(SUPERVISOR_LOCK_NAME))?;
    assert!(RuntimeOwner::acquire(&service).is_err());
    fs::remove_file(service.join(SUPERVISOR_LOCK_NAME))?;

    fs::write(service.join(CONTROL_SOCKET_NAME), b"not a socket")?;
    assert!(RuntimeOwner::acquire(&service).is_err());
    assert!(service.join(CONTROL_SOCKET_NAME).is_file());
    Ok(())
}

#[test]
fn runtime_owner_rejects_nonportable_socket_path_before_creation() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new()?;
    let service = root.path().join("a".repeat(255));
    let error = RuntimeOwner::acquire(&service)
        .err()
        .ok_or("non-portable control socket path was accepted")?;
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    assert!(!service.exists());
    Ok(())
}

/// Regression: every service that was ever halted left a directory which each
/// later status and scan reported as a fault.
#[test]
fn a_halted_services_directory_is_not_a_problem() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new()?;
    let directory = root.path().join("halted");
    drop(RuntimeOwner::acquire(&directory)?);
    assert!(directory.is_dir());

    let result = discover(root.path())?;
    assert!(result.services.is_empty());
    assert!(result.problems.is_empty(), "{:?}", result.problems);
    Ok(())
}

/// `sudo` on macOS keeps the caller's `HOME`, which is not root's.
#[test]
fn a_home_of_another_user_is_recognised() -> Result<(), Box<dyn Error>> {
    let home = TestDirectory::new()?;
    let owner = fs::symlink_metadata(home.path())?.uid();
    let other = owner.checked_add(1).unwrap_or(owner.saturating_sub(1));
    assert!(owned_by_another_user(home.path(), other));
    assert!(!owned_by_another_user(home.path(), owner));
    // A missing home stays an error of its own, never a silent fallback.
    assert!(!owned_by_another_user(&home.path().join("missing"), other));
    Ok(())
}

/// Regression: a killed supervisor leaves its socket, which was taken for a
/// running service, so it was never launched again.
#[test]
fn live_discovery_leaves_out_a_supervisor_that_was_killed() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new()?;
    let directory = root.path().join("api");
    let owner = RuntimeOwner::acquire(&directory)?;
    let socket = directory.join(CONTROL_SOCKET_NAME);
    let _listener = StdUnixListener::bind(&socket)?;
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
    assert!(discover_live(root.path())?.services.contains_key("api"));

    drop(owner);
    assert!(discover(root.path())?.services.contains_key("api"));
    assert!(!discover_live(root.path())?.services.contains_key("api"));
    Ok(())
}

/// A probe holds a free lock for an instant; a start at that moment must wait
/// for it instead of reporting a supervisor that does not exist.
#[test]
fn a_start_outlasts_a_liveness_probe_but_not_a_supervisor() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new()?;
    let directory = root.path().join("api");
    drop(RuntimeOwner::acquire(&directory)?);

    let probe = File::options()
        .read(true)
        .write(true)
        .open(directory.join(SUPERVISOR_LOCK_NAME))?;
    probe.lock_shared()?;
    assert!(!supervisor_is_active(&directory)?);
    let lock = File::options()
        .read(true)
        .write(true)
        .open(directory.join(SUPERVISOR_LOCK_NAME))?;
    assert!(lock_within(&lock, Duration::ZERO).is_err());
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        drop(probe);
    });
    lock_within(&lock, Duration::from_secs(10))?;
    release.join().map_err(|_| "the probe thread failed")?;
    drop(lock);
    let owner = RuntimeOwner::acquire(&directory)?;

    assert!(supervisor_is_active(&directory)?);
    assert!(RuntimeOwner::acquire(&directory).is_err());
    drop(owner);
    Ok(())
}

/// Regression: `-n` with a missing home only said that something was missing.
#[test]
fn a_missing_home_is_named() -> Result<(), Box<dyn Error>> {
    let error = runtime_root_from_home(std::path::Path::new("/nonexistent/home"))
        .err()
        .ok_or("a missing home was accepted")?;
    assert_eq!(error.kind(), io::ErrorKind::NotFound);
    assert!(error.to_string().contains("/nonexistent/home"));
    Ok(())
}

/// A removed, moved, or replaced directory is no longer the held one; a lookup
/// that fails otherwise must not pass for either.
#[test]
fn runtime_owner_notices_a_directory_that_is_not_its_own() -> Result<(), Box<dyn Error>> {
    let parent = TestDirectory::new()?;
    let (root, moved) = (parent.path().join("run"), parent.path().join("moved"));
    fs::create_dir(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
    let service = root.join("api");
    let owner = RuntimeOwner::acquire(&service)?;
    assert!(owner.is_in_place()?);

    fs::rename(&root, &moved)?;
    assert!(!owner.is_in_place()?);
    File::create(&root)?;
    assert!(!owner.is_in_place()?);
    fs::remove_file(&root)?;
    symlink(&root, &root)?;
    assert!(owner.is_in_place().is_err());
    fs::remove_file(&root)?;

    fs::create_dir(&root)?;
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755))?;
    let successor = RuntimeOwner::acquire(&service)?;
    assert!(successor.is_in_place()?);
    assert!(!owner.is_in_place()?);

    fs::remove_dir_all(&root)?;
    // Clients refuse a link, wherever it leads.
    symlink(&moved, &root)?;
    assert!(!owner.is_in_place()?);
    fs::remove_file(&root)?;
    fs::rename(&moved, &root)?;
    assert!(owner.is_in_place()?);
    fs::rename(&service, root.join("elsewhere"))?;
    symlink("elsewhere", &service)?;
    assert!(!owner.is_in_place()?);
    fs::remove_file(&service)?;
    fs::rename(root.join("elsewhere"), &service)?;
    assert!(owner.is_in_place()?);
    assert!(!successor.is_in_place()?);
    fs::remove_file(service.join(SUPERVISOR_LOCK_NAME))?;
    assert!(!owner.is_in_place()?);
    Ok(())
}

/// An opened lock follows its supervisor, not the path or the next supervisor
/// there.
#[test]
fn an_opened_lock_follows_its_supervisor() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new()?;
    let service = root.path().join("api");
    assert!(SupervisorLock::open(&service)?.is_none());
    let owner = RuntimeOwner::acquire(&service)?;
    let lock = SupervisorLock::open(&service)?.ok_or("the lock was not found")?;
    assert!(lock.is_held()? && lock.is_in_place()?);

    fs::rename(&service, root.path().join("moved"))?;
    let successor = RuntimeOwner::acquire(&service)?;
    assert!(lock.is_held()? && !lock.is_in_place()?);
    drop(owner);
    assert!(!lock.is_held()?);
    // Looking keeps no one from taking the lock.
    drop(successor);
    let lock = SupervisorLock::open(&service)?.ok_or("the lock was not found")?;
    assert!(!lock.is_held()?);
    RuntimeOwner::acquire(&service)?;
    Ok(())
}
