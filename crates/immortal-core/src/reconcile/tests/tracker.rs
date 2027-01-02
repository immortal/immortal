//! Deletion confirmations and the ledger that keeps them across restarts.

use std::{
    collections::BTreeMap,
    error::Error,
    fs::{self, File},
    io,
    num::NonZeroUsize,
    os::unix::fs::PermissionsExt,
};

use super::super::{
    DefinitionSnapshots, DesiredStateTracker, MAX_TRACKER_STATE_BYTES, ReconcileAction, ScanLimits,
    ScanProblem, ScanProblemKind, ScanResult, TRACKER_STATE_FILE, scan_directory,
};
use crate::test_directory::TestDirectory;

#[test]
fn tracker_checkpoint_retries_confirmed_deletion_after_restart() -> Result<(), Box<dyn Error>> {
    let runtime = TestDirectory::new("reconcile")?;
    fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700))?;
    let definitions = TestDirectory::new("reconcile")?;
    let definition = definitions.path().join("api.yml");
    fs::write(&definition, "version: 2\ncommand: [/bin/true]\n")?;
    let snapshots = DefinitionSnapshots::open(runtime.path())?;
    let config = crate::config::parse_file(&definition)?;
    snapshots.record_applied("api", &config)?;
    assert_eq!(
        snapshots.load_tracker()?.0.desired().get("api"),
        Some(&config)
    );

    let mut tracker = DesiredStateTracker::default();
    let present = scan_directory(definitions.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&present).get("api"),
        Some(&ReconcileAction::Start)
    );
    snapshots.record_tracker(&tracker)?;

    fs::remove_file(&definition)?;
    let missing = scan_directory(definitions.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&missing).get("api"),
        Some(&ReconcileAction::Keep)
    );
    snapshots.record_tracker(&tracker)?;

    let (mut restored, _problems) = snapshots.load_tracker()?;
    assert!(restored.desired().contains_key("api"));
    assert_eq!(
        restored.apply(&missing).get("api"),
        Some(&ReconcileAction::Stop)
    );
    snapshots.record_tracker(&restored)?;

    let (mut confirmed, _problems) = snapshots.load_tracker()?;
    assert_eq!(
        confirmed.apply(&missing).get("api"),
        Some(&ReconcileAction::Stop)
    );
    snapshots.remove_applied("api")?;
    confirmed.acknowledge_deletion("api");
    snapshots.record_tracker(&confirmed)?;
    assert_eq!(snapshots.load_tracker()?.0, DesiredStateTracker::default());

    let state = snapshots.directory.join(TRACKER_STATE_FILE);
    assert_eq!(fs::metadata(state)?.permissions().mode() & 0o777, 0o600);
    Ok(())
}

#[test]
fn tracker_checkpoint_rejects_malformed_unbounded_and_unsafe_state() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::symlink;

    /// Nothing of a refused ledger is used; only the recorded service is known.
    fn refused(snapshots: &DefinitionSnapshots) -> Result<bool, Box<dyn Error>> {
        let (tracker, problems) = snapshots.load_tracker()?;
        Ok(problems.len() == 1
            && tracker.desired().keys().eq(["recorded"])
            && !tracker.is_missing("recorded"))
    }

    let runtime = TestDirectory::new("reconcile")?;
    fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700))?;
    let snapshots = DefinitionSnapshots::open(runtime.path())?;
    let config = crate::config::ServiceConfig::for_command(vec!["/bin/true".to_owned()])?;
    snapshots.record_applied("recorded", &config)?;
    let state = snapshots.directory.join(TRACKER_STATE_FILE);

    fs::write(&state, "version\t1\nrecorded\t1\n")?;
    fs::set_permissions(&state, fs::Permissions::from_mode(0o644))?;
    assert!(refused(&snapshots)?);
    fs::set_permissions(&state, fs::Permissions::from_mode(0o600))?;

    for malformed in [
        "",
        "version\t2\n",
        "version\t1\nmissing-count\n",
        "version\t1\nunsafe/name\t0\n",
        "version\t1\napi\t0\napi\t1\n",
    ] {
        fs::write(&state, malformed)?;
        assert!(refused(&snapshots)?, "accepted {malformed:?}");
    }

    fs::write(&state, [0xff, 0xfe])?;
    assert!(refused(&snapshots)?);
    let file = File::create(&state)?;
    file.set_len((MAX_TRACKER_STATE_BYTES as u64).saturating_add(1))?;
    assert!(refused(&snapshots)?);

    drop(file);
    fs::remove_file(&state)?;
    let target = runtime.path().join("tracker-target");
    fs::write(&target, "version\t1\n")?;
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600))?;
    symlink(target, &state)?;
    assert!(refused(&snapshots)?);
    Ok(())
}

#[test]
fn desired_tracker_confirms_deletion_and_emits_stop_once() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    let path = directory.path().join("api.yml");
    fs::write(&path, "version: 2\ncommand: [/bin/true]\n")?;
    let mut tracker = DesiredStateTracker::new(NonZeroUsize::new(2).ok_or("invalid limit")?);

    let present = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&present).get("api"),
        Some(&ReconcileAction::Start)
    );
    assert!(tracker.desired().contains_key("api"));

    fs::remove_file(&path)?;
    let first_missing = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&first_missing).get("api"),
        Some(&ReconcileAction::Keep)
    );
    assert!(tracker.desired().contains_key("api"));

    let confirmed_missing = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&confirmed_missing).get("api"),
        Some(&ReconcileAction::Stop)
    );
    assert!(!tracker.desired().contains_key("api"));
    assert!(tracker.apply(&confirmed_missing).is_empty());
    Ok(())
}

#[test]
fn desired_tracker_never_treats_invalid_replacement_as_deletion() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    let path = directory.path().join("api.yml");
    fs::write(&path, "version: 2\ncommand: [/bin/true]\n")?;
    let mut tracker = DesiredStateTracker::default();
    let valid = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&valid).get("api"),
        Some(&ReconcileAction::Start)
    );

    fs::write(&path, "version: 2\ncommand: []\n")?;
    for _ in 0..3 {
        let invalid = scan_directory(directory.path(), ScanLimits::default())?;
        assert_eq!(
            tracker.apply(&invalid).get("api"),
            Some(&ReconcileAction::Keep)
        );
        assert_eq!(
            tracker
                .desired()
                .get("api")
                .map(|config| config.command.as_slice()),
            Some(["/bin/true".to_owned()].as_slice())
        );
    }
    Ok(())
}

#[test]
fn desired_tracker_does_not_confirm_deletion_from_incomplete_scans() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    let path = directory.path().join("api.yml");
    fs::write(&path, "version: 2\ncommand: [/bin/true]\n")?;
    let mut tracker = DesiredStateTracker::default();
    let valid = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&valid).get("api"),
        Some(&ReconcileAction::Start)
    );
    fs::remove_file(path)?;

    for _ in 0..3 {
        let incomplete = ScanResult {
            definitions: BTreeMap::new(),
            problems: vec![ScanProblem {
                path: directory.path().to_owned(),
                kind: ScanProblemKind::Io(io::Error::other("injected enumeration failure")),
            }],
        };
        assert_eq!(
            tracker.apply(&incomplete).get("api"),
            Some(&ReconcileAction::Keep)
        );
        assert!(tracker.desired().contains_key("api"));
    }

    let complete = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&complete).get("api"),
        Some(&ReconcileAction::Keep)
    );
    assert_eq!(
        tracker.apply(&complete).get("api"),
        Some(&ReconcileAction::Stop)
    );
    Ok(())
}

#[test]
fn desired_tracker_reports_semantic_restart_and_disabled_stop() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    let path = directory.path().join("api.yml");
    let mut tracker = DesiredStateTracker::default();
    fs::write(&path, "version: 2\ncommand: [/bin/true]\n")?;
    let first = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&first).get("api"),
        Some(&ReconcileAction::Start)
    );

    fs::write(&path, "version: 2\ncommand: [/bin/false]\n")?;
    let changed = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&changed).get("api"),
        Some(&ReconcileAction::Restart)
    );
    assert_eq!(
        tracker.apply(&changed).get("api"),
        Some(&ReconcileAction::Keep)
    );

    fs::write(&path, "version: 2\nenabled: false\ncommand: [/bin/false]\n")?;
    let disabled = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&disabled).get("api"),
        Some(&ReconcileAction::Stop)
    );
    assert_eq!(
        tracker.apply(&disabled).get("api"),
        Some(&ReconcileAction::Keep)
    );

    fs::write(&path, "version: 2\ncommand: [/bin/false]\n")?;
    let reenabled = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&reenabled).get("api"),
        Some(&ReconcileAction::Start)
    );
    Ok(())
}
