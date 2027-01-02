use std::{
    error::Error,
    fs, io,
    os::unix::{fs::PermissionsExt, net::UnixListener as StdUnixListener},
    path::Path,
};

use super::{
    ActionError, DiscoveryRoot, RuntimeDiscovery, RuntimeOrigin, RuntimeScope, Target,
    discover_from_roots, discovery_roots_with, select_targets,
};
use crate::test_directory::TestDirectory;

fn bind_discovered_service(root: &Path, name: &str) -> Result<StdUnixListener, Box<dyn Error>> {
    let directory = root.join(name);
    fs::create_dir(&directory)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    let socket = directory.join("immortal.sock");
    let listener = StdUnixListener::bind(&socket)?;
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[test]
fn automatic_roots_merge_scopes_and_reject_ambiguous_names() -> Result<(), Box<dyn Error>> {
    let system = TestDirectory::new("control")?;
    let user = TestDirectory::new("control")?;
    let _system_listener = bind_discovered_service(system.path(), "api")?;
    let _user_listener = bind_discovered_service(user.path(), "api")?;
    let roots = vec![
        DiscoveryRoot {
            origin: RuntimeOrigin::System,
            path: system.path().to_owned(),
            user_owned: false,
            optional: true,
        },
        DiscoveryRoot {
            origin: RuntimeOrigin::User,
            path: user.path().to_owned(),
            user_owned: true,
            optional: true,
        },
    ];
    let mut diagnostics = Vec::new();
    let (services, failed) = discover_from_roots(roots, &mut diagnostics)?;
    assert!(!failed);
    assert_eq!(diagnostics, Vec::<u8>::new());
    assert_eq!(services.len(), 2);
    assert!(matches!(
        select_targets(services, &Target::Service("api".to_owned()), false),
        Err(ActionError::AmbiguousService(service)) if service == "api"
    ));
    Ok(())
}

#[test]
fn automatic_roots_isolate_an_unsafe_peer_root() -> Result<(), Box<dyn Error>> {
    let system = TestDirectory::new("control")?;
    let user = TestDirectory::new("control")?;
    let _listener = bind_discovered_service(user.path(), "worker")?;
    fs::set_permissions(system.path(), fs::Permissions::from_mode(0o777))?;
    let roots = vec![
        DiscoveryRoot {
            origin: RuntimeOrigin::System,
            path: system.path().to_owned(),
            user_owned: false,
            optional: true,
        },
        DiscoveryRoot {
            origin: RuntimeOrigin::User,
            path: user.path().to_owned(),
            user_owned: true,
            optional: true,
        },
    ];
    let mut diagnostics = Vec::new();
    let (services, failed) = discover_from_roots(roots, &mut diagnostics)?;
    assert!(failed);
    assert_eq!(services.len(), 1);
    assert_eq!(
        services.first().map(|service| service.origin),
        Some(RuntimeOrigin::User)
    );
    assert_ne!(diagnostics, Vec::<u8>::new());
    Ok(())
}

#[test]
fn automatic_roots_isolate_user_path_resolution_failure() {
    let (roots, error) =
        discovery_roots_with(&RuntimeDiscovery::Automatic(RuntimeScope::All), || {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "missing home",
            ))
        });
    assert!(error.is_some());
    assert_eq!(roots.len(), 1);
    assert_eq!(
        roots.first().map(|root| root.origin),
        Some(RuntimeOrigin::System)
    );
}

/// Regression: an account whose home does not exist has no user services, but
/// every command it ran ended with the partial-failure status.
#[test]
fn a_missing_home_is_an_empty_user_root() {
    let discovery = RuntimeDiscovery::Automatic(RuntimeScope::All);
    let (roots, error) = discovery_roots_with(&discovery, || Err(io::ErrorKind::NotFound.into()));
    assert_eq!(roots.len(), 1, "the system root remains");
    assert!(error.is_none());

    let (_, error) =
        discovery_roots_with(&discovery, || Err(io::ErrorKind::PermissionDenied.into()));
    assert!(error.is_some(), "an unsafe home is still reported");
}
