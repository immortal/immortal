//! What stays owed, and withheld, while a supervisor holds its lock without a
//! control socket that can be asked.

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fs,
    path::Path,
};

use immortal_core::{
    config::ServiceConfig,
    reconcile::{
        DefinitionSnapshots, DesiredStateTracker, LaunchConcurrency, ReconcileAction, ScanLimits,
        scan_directory,
    },
    runtime::{RuntimeOwner, discover_live},
};

use super::{
    super::{
        super::ReconcileAction as DirectoryAction, errors::ServiceFailureKind,
        planning::running_configuration, stops::apply_stops,
    },
    OperationalState,
};
use crate::test_directory::TestDirectory;

fn action(root: &Path) -> DirectoryAction {
    DirectoryAction {
        directory: root.join("definitions"),
        runtime_directory: root.to_owned(),
        scan_interval_seconds: 30,
        supervisor_binary: "immortal".into(),
        launch_concurrency: LaunchConcurrency::default(),
        once: false,
        dry_run: false,
    }
}

fn running(command: &str) -> Result<ServiceConfig, Box<dyn Error>> {
    Ok(ServiceConfig::for_command(vec![command.to_owned()])?)
}

/// Regression: a retry that found no usable socket dropped the unsettled stop, so
/// enabling the service again was no change and it stayed down.
#[tokio::test]
async fn a_retry_without_a_socket_keeps_the_stop_unsettled() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new("reconcile")?;
    let snapshots = DefinitionSnapshots::open(root.path())?;
    let supervisor = RuntimeOwner::acquire(&root.path().join("api"))?;
    let enabled = running("/bin/true")?;
    let mut disabled = enabled.clone();
    disabled.enabled = false;
    let mut operational = OperationalState {
        known: BTreeMap::from([("api".to_owned(), enabled.clone())]),
        unanswered_stops: BTreeSet::from(["api".to_owned()]),
        ..OperationalState::default()
    };

    assert!(
        operational
            .settle_unanswered_stop("api", &disabled, false)
            .is_some()
    );
    operational
        .pending
        .insert("api".to_owned(), ReconcileAction::Stop);
    let outcome = apply_stops(
        &action(root.path()),
        &BTreeMap::from([("api".to_owned(), disabled)]),
        &snapshots,
        &mut operational,
        &discover_live(root.path())?,
    )
    .await?;
    drop(supervisor);
    assert_eq!(outcome.failures.len(), 1);

    operational.settle_unanswered_stop("api", &enabled, false);
    assert!(
        operational.known.is_empty(),
        "only the supervisor knows whether it was disabled"
    );
    Ok(())
}

/// Regression: a disabled definition that was edited hid the command which its
/// supervisor was launched with, and that command ran twice after a rename.
#[tokio::test]
async fn a_silent_supervisor_withholds_every_command_it_may_run() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new("reconcile")?;
    let action = action(root.path());
    fs::create_dir(&action.directory)?;
    let define = |name: &str, command: &str| {
        fs::write(
            action.directory.join(format!("{name}.yml")),
            format!("version: 2\ncommand: [{command}]\n"),
        )
    };
    let mut tracker = DesiredStateTracker::default();
    define("old", "/bin/edited")?;
    tracker.apply(&scan_directory(&action.directory, ScanLimits::default())?);
    fs::remove_file(action.directory.join("old.yml"))?;
    define("launched", "/bin/launched")?;
    define("applied", "/bin/applied")?;
    define("edited", "/bin/edited")?;
    define("observed", "/bin/observed")?;
    define("other", "/bin/other")?;
    let mut pending = tracker.apply(&scan_directory(&action.directory, ScanLimits::default())?);

    pending.retain(|_, planned| *planned != ReconcileAction::Keep);

    let snapshots = DefinitionSnapshots::open(root.path())?;
    snapshots.publish("old", &running("/bin/launched")?)?;
    snapshots.record_applied("old", &running("/bin/applied")?)?;
    let supervisor = RuntimeOwner::acquire(&root.path().join("old"))?;
    let mut operational = OperationalState {
        known: BTreeMap::from([("old".to_owned(), running("/bin/edited")?)]),
        pending,
        ..OperationalState::default()
    };
    fs::create_dir(root.path().join(".definitions/old.observed.argv"))?;
    assert!(
        operational
            .record_observed_command("old", vec!["/bin/observed".to_owned()], &snapshots)
            .is_err()
    );
    let withheld = operational
        .withhold_moved(&action, &tracker, &discover_live(root.path())?, &snapshots)
        .await;
    drop(supervisor);

    assert_eq!(withheld.len(), 4, "{withheld:?}");
    for name in ["launched", "applied", "edited", "observed"] {
        assert!(!operational.pending.contains_key(name), "{name}");
    }
    assert!(operational.pending.contains_key("other"));
    Ok(())
}

/// Regression: a record of an enabled service was believed while its supervisor
/// could not be asked. Once it could, nobody noticed that it had been disabled.
#[tokio::test]
async fn a_record_is_not_believed_beside_a_silent_supervisor() -> Result<(), Box<dyn Error>> {
    let root = TestDirectory::new("reconcile")?;
    let snapshots = DefinitionSnapshots::open(root.path())?;
    let config = running("/bin/true")?;
    snapshots.record_applied("api", &config)?;
    let supervisor = RuntimeOwner::acquire(&root.path().join("api"))?;
    let held = running_configuration("api", &config, None, root.path(), &snapshots).await;
    drop(supervisor);
    assert!(
        matches!(held, Err(ServiceFailureKind::ActiveWithoutControl)),
        "{held:?}"
    );
    assert!(
        running_configuration("api", &config, None, root.path(), &snapshots)
            .await
            .is_ok()
    );
    Ok(())
}
