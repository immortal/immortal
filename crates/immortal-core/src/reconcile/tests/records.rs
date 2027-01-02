//! Names that cannot be supervised, and state left by an interrupted manager.

use std::{error::Error, fs, io, os::unix::fs::PermissionsExt};

use super::{
    DefinitionSnapshots, DesiredStateTracker, ReconcileAction, ScanLimits, ScanProblemKind,
    TestDirectory, scan_directory,
};
use crate::{
    config::{MAX_CONFIG_BYTES, ServiceConfig, parse_file},
    reconcile::{
        DirectoryIdentity,
        limits::{DEFAULT_MAX_DEFINITIONS, MAX_RECORDED_SERVICES},
        snapshots::TRACKER_STATE_FILE,
    },
    status::{MAX_STATUS_COMMAND_BYTES, reported_command},
};

const DEFINITION: &str = "version: 2\ncommand: [/bin/true]\n";

fn snapshots(runtime: &TestDirectory) -> Result<DefinitionSnapshots, Box<dyn Error>> {
    fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700))?;
    Ok(DefinitionSnapshots::open(runtime.path())?)
}

#[test]
fn observed_command_preserves_argv_without_becoming_a_configuration() -> Result<(), Box<dyn Error>>
{
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    let command = reported_command(&[
        "/bin/true".to_owned(),
        String::new(),
        "line\nnext line".to_owned(),
        "é".repeat(MAX_STATUS_COMMAND_BYTES),
    ]);
    assert_ne!(reported_command(&command), command);
    snapshots.record_observed_command("api", &command)?;

    assert_eq!(snapshots.load_observed_command("api")?, Some(command));
    assert!(snapshots.load_launched("api")?.is_none());
    let (restored, problems) = snapshots.load_tracker()?;
    assert!(problems.is_empty());
    assert!(restored.knows_services());
    assert!(restored.desired().is_empty());

    snapshots.remove_applied("api")?;
    assert!(snapshots.load_observed_command("api")?.is_none());
    Ok(())
}

#[test]
fn observed_command_rejects_invalid_argv_and_damaged_records() -> Result<(), Box<dyn Error>> {
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    let invalid = snapshots.record_observed_command("api", &["/bin/true\0other".to_owned()]);
    assert_eq!(
        invalid.err().map(|error| error.kind()),
        Some(io::ErrorKind::InvalidInput)
    );

    snapshots.record_observed_command("api", &["/bin/true".to_owned()])?;
    let path = snapshots.directory.join("api.observed.argv");
    for invalid in [b"2\n/bin/true\0".as_slice(), b"1\n/bin/true", b"1\n\0"] {
        fs::write(&path, invalid)?;
        let loaded = snapshots.load_observed_command("api");
        assert_eq!(
            loaded.err().map(|error| error.kind()),
            Some(io::ErrorKind::InvalidData)
        );
    }
    Ok(())
}

/// Regression: a name too long for a control socket was accepted and recorded,
/// and its state file name then kept the manager from ever starting again.
#[test]
fn a_name_too_long_for_its_socket_is_a_problem_and_others_stay() -> Result<(), Box<dyn Error>> {
    let definitions = TestDirectory::new("reconcile")?;
    for name in ["api".to_owned(), "n".repeat(248)] {
        fs::write(definitions.path().join(format!("{name}.yml")), DEFINITION)?;
    }
    let mut scan = scan_directory(definitions.path(), ScanLimits::default())?;
    scan.reject_unreachable(definitions.path());

    assert_eq!(scan.definitions.keys().collect::<Vec<_>>(), ["api"]);
    let [problem] = scan.problems.as_slice() else {
        return Err(format!("expected one problem: {:?}", scan.problems).into());
    };
    assert!(matches!(
        problem.kind,
        ScanProblemKind::ControlPathTooLong { bytes } if bytes > 248
    ));
    assert!(problem.to_string().contains("socket"), "{problem}");
    Ok(())
}

#[test]
fn a_recorded_name_without_possible_state_does_not_stop_the_manager() -> Result<(), Box<dyn Error>>
{
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    let state = snapshots.directory.join(TRACKER_STATE_FILE);
    fs::write(&state, format!("version\t1\n{}\t0\n", "n".repeat(248)))?;
    fs::set_permissions(&state, fs::Permissions::from_mode(0o600))?;
    assert_eq!(snapshots.load_tracker()?.0, DesiredStateTracker::default());
    Ok(())
}

/// Regression: a manager that ended between a launch and its record forgot the
/// service, so deleting its definition left it running for good.
#[test]
fn a_launch_that_was_never_recorded_is_still_deleted() -> Result<(), Box<dyn Error>> {
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    let config = ServiceConfig::for_command(vec!["/bin/true".to_owned()])?;
    let definitions = TestDirectory::new("reconcile")?;
    fs::write(definitions.path().join("api.yml"), DEFINITION)?;
    let mut tracker = DesiredStateTracker::default();
    tracker.apply(&scan_directory(definitions.path(), ScanLimits::default())?);
    snapshots.record_tracker(&tracker)?;
    let _path = snapshots.publish("api", &config)?;

    let (mut restored, _problems) = snapshots.load_tracker()?;
    assert_eq!(restored.desired().get("api"), Some(&config));
    assert!(!restored.is_missing("api"));

    fs::remove_file(definitions.path().join("api.yml"))?;
    let missing = scan_directory(definitions.path(), ScanLimits::default())?;
    restored.apply(&missing);
    assert!(restored.is_missing("api"));
    assert_eq!(
        restored.apply(&missing).get("api"),
        Some(&ReconcileAction::Stop)
    );

    snapshots.remove_applied("api")?;
    assert!(snapshots.load_launched("api")?.is_none());
    Ok(())
}

/// Regression: with a full directory, renaming one definition exceeded the
/// ledger and stopped reconciliation of every service.
#[test]
fn a_full_directory_can_replace_every_definition() -> Result<(), Box<dyn Error>> {
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    let config = ServiceConfig::for_command(vec!["/bin/true".to_owned()])?;
    let mut tracker = DesiredStateTracker::default();
    for index in 0..MAX_RECORDED_SERVICES {
        tracker.desired.insert(format!("s{index}"), config.clone());
    }
    assert!(tracker.desired.len() > DEFAULT_MAX_DEFINITIONS);
    snapshots.record_tracker(&tracker)?;
    let restored = snapshots.load_tracker()?.0;
    assert_eq!(restored.unreadable.len(), MAX_RECORDED_SERVICES);

    tracker.desired.insert("one-more".to_owned(), config);
    assert!(snapshots.record_tracker(&tracker).is_err());
    Ok(())
}

/// Regression: a service started by hand whose record could not be written was
/// forgotten by the next manager, and ran on once its definition was deleted.
#[test]
fn a_service_without_a_record_is_still_deleted() -> Result<(), Box<dyn Error>> {
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    let config = ServiceConfig::for_command(vec!["/bin/true".to_owned()])?;
    let mut tracker = DesiredStateTracker::default();
    tracker.desired.insert("api".to_owned(), config);
    snapshots.record_tracker(&tracker)?;

    let (mut restored, problems) = snapshots.load_tracker()?;
    assert!(problems.is_empty(), "{problems:?}");
    assert!(restored.desired().is_empty());
    let definitions = TestDirectory::new("reconcile")?;
    let missing = scan_directory(definitions.path(), ScanLimits::default())?;
    restored.apply(&missing);
    assert!(restored.is_missing("api"));
    assert_eq!(
        restored.apply(&missing).get("api"),
        Some(&ReconcileAction::Stop)
    );
    Ok(())
}

/// Regression: one record that was damaged, or whose working directory was
/// gone, kept the manager from starting, and every service unmanaged.
#[test]
fn a_bad_record_stays_with_its_service() -> Result<(), Box<dyn Error>> {
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    let config = ServiceConfig::for_command(vec!["/bin/true".to_owned()])?;
    let mut homeless = config.clone();
    homeless.working_directory = Some("/var/tmp/immortal-no-such-directory".into());
    snapshots.record_applied("homeless", &homeless)?;
    for name in ["broken", "open", "good"] {
        snapshots.record_applied(name, &config)?;
    }
    fs::write(snapshots.directory.join("broken.applied.yml"), "command: [")?;
    fs::set_permissions(
        snapshots.directory.join("open.applied.yml"),
        fs::Permissions::from_mode(0o644),
    )?;

    let (mut tracker, problems) = snapshots.load_tracker()?;
    assert_eq!(tracker.desired().get("homeless"), Some(&homeless));
    assert_eq!(tracker.desired().get("good"), Some(&config));
    assert_eq!(tracker.desired().len(), 2);
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert!(
        problems.iter().any(|problem| problem.contains("`broken`")),
        "{problems:?}"
    );

    // Without its definition such a service is stopped like any other, also
    // when the manager ends before the deletion is confirmed.
    let definitions = TestDirectory::new("reconcile")?;
    let missing = scan_directory(definitions.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&missing).get("broken"),
        Some(&ReconcileAction::Keep)
    );
    snapshots.record_tracker(&tracker)?;
    let (mut tracker, _problems) = snapshots.load_tracker()?;
    assert!(tracker.is_missing("broken"));
    let actions = tracker.apply(&missing);
    for name in ["broken", "open"] {
        assert_eq!(actions.get(name), Some(&ReconcileAction::Stop));
        snapshots.remove_applied(name)?;
        tracker.acknowledge_deletion(name);
        assert!(!tracker.is_missing(name));
    }
    Ok(())
}

/// Regression: a service launched from a snapshot that never got its name was
/// restarted by the next manager, which took the older record for what runs.
#[test]
fn an_outdated_launch_record_does_not_outlive_a_launch() -> Result<(), Box<dyn Error>> {
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    let old = ServiceConfig::for_command(vec!["/bin/true".to_owned()])?;
    let new = ServiceConfig::for_command(vec!["/bin/false".to_owned()])?;
    snapshots.publish("api", &old)?;
    snapshots.record_applied("api", &old)?;

    let mut staged = snapshots.stage("api", &new)?;
    snapshots.record_launch("api", &new, &staged)?;
    assert_eq!(snapshots.load_applied("api")?, Some(new.clone()));
    assert_eq!(snapshots.load_launched("api")?, None);

    staged.publish()?;
    snapshots.record_launch("api", &new, &staged)?;
    assert_eq!(snapshots.load_launched("api")?, Some(new));
    Ok(())
}

/// Regression: a damaged launch record restarted its service without a word.
#[test]
fn a_damaged_launch_record_is_reported() -> Result<(), Box<dyn Error>> {
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    let config = ServiceConfig::for_command(vec!["/bin/true".to_owned()])?;
    for name in ["api", "peer"] {
        snapshots.publish(name, &config)?;
        snapshots.record_applied(name, &config)?;
    }
    fs::write(snapshots.directory.join("api.launch.yml"), b"bad\xff")?;
    let (tracker, problems) = snapshots.load_tracker()?;
    assert_eq!(tracker.desired().len(), 2);
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems
            .iter()
            .all(|problem| problem.contains("service `api`: unusable launch record")),
        "{problems:?}"
    );
    Ok(())
}

/// Regression: a compact definition could be launched, but what was recorded
/// of it was too large to be read again.
#[test]
fn a_definition_too_large_for_its_record_is_refused() -> Result<(), Box<dyn Error>> {
    let definitions = TestDirectory::new("reconcile")?;
    let padding: String = (0..8)
        .map(|index| format!("  A{index}: {}\n", "x".repeat(MAX_CONFIG_BYTES / 8 - 1_750)))
        .collect::<Vec<_>>()
        .concat();
    let definition = |arguments: usize| {
        format!(
            "version: 2\ncommand: [/bin/true{}]\nenvironment:\n{padding}",
            ",a".repeat(arguments)
        )
    };
    fs::write(definitions.path().join("fat.yml"), definition(4_000))?;
    fs::write(definitions.path().join("fits.yml"), definition(100))?;
    let scan = scan_directory(definitions.path(), ScanLimits::default())?;
    assert_eq!(scan.definitions.keys().collect::<Vec<_>>(), ["fits"]);
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    for definition in scan.definitions.values() {
        snapshots.record_applied("fits", &definition.config)?;
        assert_eq!(
            snapshots.load_applied("fits")?.as_ref(),
            Some(&definition.config)
        );
    }
    Ok(())
}

#[test]
fn a_staged_launch_is_invisible_until_it_is_published() -> Result<(), Box<dyn Error>> {
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    let config = ServiceConfig::for_command(vec!["/bin/true".to_owned()])?;
    drop(snapshots.stage("api", &config)?);
    assert_eq!(fs::read_dir(&snapshots.directory)?.count(), 0);

    let mut staged = snapshots.stage("api", &config)?;
    assert!(snapshots.load_launched("api")?.is_none());
    staged.publish()?;
    assert_eq!(snapshots.load_launched("api")?, Some(config.clone()));

    // One that cannot get its name can still be launched from where it is.
    fs::create_dir(snapshots.directory.join("web.launch.yml"))?;
    let mut staged = snapshots.stage("web", &config)?;
    assert!(staged.publish().is_err());
    assert_eq!(parse_file(staged.path())?, config);
    drop(staged);
    fs::remove_dir(snapshots.directory.join("web.launch.yml"))?;
    assert_eq!(fs::read_dir(&snapshots.directory)?.count(), 1);
    Ok(())
}

#[test]
fn one_manager_at_a_time_holds_a_runtime_root() -> Result<(), Box<dyn Error>> {
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    let leftover = snapshots.directory.join(".api.1.0.tmp");
    fs::write(&leftover, "")?;
    let held = snapshots.lock()?;
    assert!(!leftover.exists());
    assert_eq!(
        DefinitionSnapshots::open(runtime.path())?
            .lock()
            .err()
            .map(|error| error.kind()),
        Some(io::ErrorKind::WouldBlock)
    );
    assert!(held.is_current());
    drop(held);
    let held = snapshots.lock()?;

    // A removed directory leaves the lock without an effect.
    fs::remove_dir(&snapshots.directory)?;
    assert!(!held.is_current());
    let _next = DefinitionSnapshots::open(runtime.path())?.lock()?;
    assert!(!held.is_current());
    Ok(())
}

/// Regression: an unmounted definitions filesystem left an empty directory,
/// and every service was halted as deleted.
#[test]
fn an_empty_directory_in_place_of_another_deletes_nothing() -> Result<(), Box<dyn Error>> {
    let parent = TestDirectory::new("reconcile")?;
    let directory = parent.path().join("definitions");
    fs::create_dir(&directory)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755))?;
    fs::write(directory.join("api.yml"), DEFINITION)?;
    let mut previous = None;
    let mut tracker = DesiredStateTracker::default();
    let mut pass = |tracker: &mut DesiredStateTracker| -> Result<_, Box<dyn Error>> {
        let mut scan = scan_directory(&directory, ScanLimits::default())?;
        scan.distrust_empty_replacement(&directory, &mut previous);
        Ok((tracker.apply(&scan).remove("api"), scan.problems.len()))
    };
    pass(&mut tracker)?;

    fs::rename(&directory, parent.path().join("mounted"))?;
    fs::create_dir(&directory)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o755))?;
    for _scan in 0..3 {
        assert_eq!(pass(&mut tracker)?, (Some(ReconcileAction::Keep), 1));
    }
    // Regression: a broken definition made the new directory the trusted one,
    // and its removal then deleted every service.
    for name in ["other.yml", "api.yml"] {
        fs::write(directory.join(name), "version: 1\n")?;
        for _scan in 0..3 {
            assert_eq!(pass(&mut tracker)?.0, Some(ReconcileAction::Keep));
        }
        fs::remove_file(directory.join(name))?;
        for _scan in 0..3 {
            assert_eq!(pass(&mut tracker)?, (Some(ReconcileAction::Keep), 1));
        }
    }

    // The next manager knows the directory from the record.
    let runtime = TestDirectory::new("reconcile")?;
    let snapshots = snapshots(&runtime)?;
    assert_eq!(snapshots.load_directory()?, None);
    let held = DirectoryIdentity::of(&parent.path().join("mounted"))?.to_string();
    snapshots.record_directory(&held)?;
    let mut restored = snapshots.load_directory()?;
    assert_eq!(restored, Some(held));
    let mut scan = scan_directory(&directory, ScanLimits::default())?;
    scan.distrust_empty_replacement(&directory, &mut restored);
    assert_eq!(scan.problems.len(), 1);

    // Emptying the directory that held the definitions does delete them.
    fs::remove_dir(&directory)?;
    fs::rename(parent.path().join("mounted"), &directory)?;
    fs::remove_file(directory.join("api.yml"))?;
    assert_eq!(pass(&mut tracker)?, (Some(ReconcileAction::Keep), 0));
    assert_eq!(pass(&mut tracker)?, (Some(ReconcileAction::Stop), 0));
    Ok(())
}

/// Regression: a directory scan accepted an account no supervisor could use,
/// so the running service was ended for it.
#[test]
fn a_definition_with_an_unknown_account_is_a_problem() -> Result<(), Box<dyn Error>> {
    let definitions = TestDirectory::new("reconcile")?;
    fs::write(
        definitions.path().join("api.yml"),
        format!("{DEFINITION}user: immortal-no-such-user\n"),
    )?;
    let scan = scan_directory(definitions.path(), ScanLimits::default())?;
    assert!(scan.definitions.is_empty());
    assert!(
        scan.problems
            .iter()
            .any(|problem| problem.to_string().contains("immortal-no-such-user")),
        "{:?}",
        scan.problems
    );
    Ok(())
}
