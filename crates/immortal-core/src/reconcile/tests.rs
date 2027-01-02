//! Cross-module reconciliation contract tests.

mod dependencies;
mod records;
mod tracker;

use std::{
    collections::BTreeMap,
    error::Error,
    fs::{self},
    num::NonZeroUsize,
    os::unix::fs::PermissionsExt,
    path::Path,
};

use super::{
    DefinitionSnapshots, DesiredStateTracker, LaunchConcurrency, MAX_CONCURRENT_LAUNCHES,
    ReconcileAction, ScanLimits, ScanProblemKind, ScanResult, canonical_definitions_directory,
    compare, metadata_changed, scan_directory,
};
use crate::config::{MAX_CONFIG_BYTES, ServiceConfig};
use crate::test_directory::TestDirectory;

#[test]
fn launch_concurrency_rejects_zero_and_values_above_the_hard_bound() {
    assert!(LaunchConcurrency::new(0).is_err());
    assert_eq!(
        LaunchConcurrency::new(MAX_CONCURRENT_LAUNCHES).map(LaunchConcurrency::get),
        Ok(MAX_CONCURRENT_LAUNCHES)
    );
    assert!(LaunchConcurrency::new(MAX_CONCURRENT_LAUNCHES + 1).is_err());
}

#[test]
fn scans_only_top_level_visible_yml_files() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    fs::write(
        directory.path().join("api.yml"),
        "version: 2\ncommand: [/bin/true]\n",
    )?;
    fs::write(
        directory.path().join("notes.yaml"),
        "version: 2\ncommand: [/bin/false]\n",
    )?;
    fs::write(
        directory.path().join(".hidden.yml"),
        "version: 2\ncommand: [/bin/false]\n",
    )?;
    fs::create_dir(directory.path().join("nested"))?;
    fs::write(
        directory.path().join("nested/worker.yml"),
        "version: 2\ncommand: [/bin/false]\n",
    )?;

    let scan = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(scan.definitions.len(), 1);
    assert!(scan.definitions.contains_key("api"));
    assert!(scan.problems.is_empty());
    Ok(())
}

#[test]
fn canonicalizes_a_real_definitions_directory() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    let canonical = canonical_definitions_directory(directory.path())?;
    assert!(canonical.is_absolute());
    assert_eq!(canonical, fs::canonicalize(directory.path())?);
    Ok(())
}

#[test]
fn normalized_snapshot_is_owner_only_and_atomically_replaceable() -> Result<(), Box<dyn Error>> {
    let runtime = TestDirectory::new("reconcile")?;
    fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700))?;
    let snapshots = DefinitionSnapshots::open(runtime.path())?;
    let first = crate::config::parse_str("version: 2\ncommand: [/bin/true]\n")?;
    let path = snapshots.publish("api", &first)?;
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(crate::config::parse_file(&path)?, first);

    let second = crate::config::parse_str("version: 2\ncommand: [/bin/false]\n")?;
    assert_eq!(snapshots.publish("api", &second)?, path);
    assert_eq!(crate::config::parse_file(&path)?, second);
    snapshots.record_applied("api", &first)?;
    assert_eq!(snapshots.load_applied("api")?, Some(first));
    snapshots.remove_applied("api")?;
    assert_eq!(snapshots.load_applied("api")?, None);
    assert!(
        fs::read_dir(runtime.path().join(".definitions"))?.all(|entry| {
            entry.is_ok_and(|entry| entry.path().extension().is_none_or(|value| value != "tmp"))
        })
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_a_symlinked_definitions_directory() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::symlink;

    let parent = TestDirectory::new("reconcile")?;
    let target = parent.path().join("target");
    let link = parent.path().join("definitions");
    fs::create_dir(&target)?;
    symlink(&target, &link)?;
    assert!(canonical_definitions_directory(&link).is_err());
    Ok(())
}

#[test]
fn file_identity_detects_same_sized_replacement() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    let first = directory.path().join("first.yml");
    let second = directory.path().join("second.yml");
    fs::write(&first, b"1234")?;
    fs::write(&second, b"1234")?;
    assert!(metadata_changed(
        &fs::metadata(first)?,
        &fs::metadata(second)?
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_and_unsafe_names_without_losing_valid_services() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::symlink;

    let directory = TestDirectory::new("reconcile")?;
    let target = directory.path().join("target");
    fs::write(&target, "version: 2\ncommand: [/bin/true]\n")?;
    symlink(&target, directory.path().join("linked.yml"))?;
    fs::write(
        directory.path().join("unsafe name.yml"),
        "version: 2\ncommand: [/bin/true]\n",
    )?;
    fs::write(
        directory.path().join("valid.yml"),
        "version: 2\ncommand: [/bin/true]\n",
    )?;

    let scan = scan_directory(directory.path(), ScanLimits::default())?;
    assert!(scan.definitions.contains_key("valid"));
    assert!(
        scan.problems
            .iter()
            .any(|problem| matches!(problem.kind, ScanProblemKind::Symlink))
    );
    assert!(
        scan.problems
            .iter()
            .any(|problem| matches!(problem.kind, ScanProblemKind::UnsafeName))
    );
    Ok(())
}

#[test]
fn isolates_invalid_files_and_enforces_definition_limit() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    fs::write(
        directory.path().join("a.yml"),
        "version: 2\ncommand: [/bin/true]\n",
    )?;
    fs::write(directory.path().join("b.yml"), "not: [valid\n")?;
    fs::write(
        directory.path().join("c.yml"),
        "version: 2\ncommand: [/bin/true]\n",
    )?;

    let scan = scan_directory(directory.path(), ScanLimits { max_definitions: 2 })?;
    assert!(scan.definitions.len() <= 2);
    assert!(scan.problems.iter().any(|problem| matches!(
        problem.kind,
        ScanProblemKind::Config(_) | ScanProblemKind::DefinitionLimit
    )));
    assert!(
        scan.problems
            .iter()
            .any(|problem| matches!(problem.kind, ScanProblemKind::DefinitionLimit))
    );
    Ok(())
}

/// Regression: which services survived the limit depended on `read_dir` order.
///
/// Definitions were truncated as they were enumerated and only sorted
/// afterwards, so an over-limit directory kept whichever files the filesystem
/// happened to return first. Two passes over the same directory could keep
/// different services, starting and stopping them in a loop. The surviving set
/// must be the lexicographically first definitions, every time.
#[test]
fn enforces_the_definition_limit_in_a_stable_order() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    for name in ["e", "b", "d", "a", "c"] {
        fs::write(
            directory.path().join(format!("{name}.yml")),
            "version: 2\ncommand: [/bin/true]\n",
        )?;
    }

    let limits = ScanLimits { max_definitions: 3 };
    let scan = scan_directory(directory.path(), limits)?;
    let kept: Vec<&str> = scan.definitions.keys().map(String::as_str).collect();
    assert_eq!(kept, ["a", "b", "c"]);

    let rejected: Vec<&Path> = scan
        .problems
        .iter()
        .filter(|problem| matches!(problem.kind, ScanProblemKind::DefinitionLimit))
        .map(|problem| problem.path.as_path())
        .collect();
    assert_eq!(
        rejected,
        [
            directory.path().join("d.yml").as_path(),
            directory.path().join("e.yml").as_path()
        ]
    );

    let repeated = scan_directory(directory.path(), limits)?;
    assert_eq!(
        repeated.definitions.keys().collect::<Vec<_>>(),
        scan.definitions.keys().collect::<Vec<_>>(),
        "repeated passes must agree, or reconciliation flaps"
    );
    Ok(())
}

#[test]
fn rejects_an_oversized_definition_without_allocating_it() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    let path = directory.path().join("large.yml");
    let file = fs::File::create(&path)?;
    file.set_len((MAX_CONFIG_BYTES as u64).saturating_add(1))?;

    let scan = scan_directory(directory.path(), ScanLimits::default())?;
    assert!(scan.definitions.is_empty());
    assert!(scan.problems.iter().any(|problem| matches!(
        problem.kind,
        ScanProblemKind::Config(crate::config::ConfigError::TooLarge { .. })
    )));
    Ok(())
}

#[test]
fn compares_semantics_instead_of_file_metadata() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    fs::write(
        directory.path().join("api.yml"),
        "version: 2\ncommand: [/bin/true]\n",
    )?;
    let first = scan_directory(directory.path(), ScanLimits::default())?;
    fs::write(
        directory.path().join("api.yml"),
        "version: 2\ncommand: [/bin/true]\n# metadata-only change\n",
    )?;
    let second = scan_directory(directory.path(), ScanLimits::default())?;
    let old = first.definitions.get("api").map(|value| &value.config);
    let new = second.definitions.get("api").map(|value| &value.config);
    assert_eq!(compare(old, new), ReconcileAction::Keep);
    Ok(())
}

#[test]
fn invalid_replacement_retains_last_known_good() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("reconcile")?;
    let path = directory.path().join("api.yml");
    fs::write(&path, "version: 2\ncommand: [/bin/true]\n")?;
    let mut tracker = DesiredStateTracker::new(NonZeroUsize::new(1).ok_or("invalid limit")?);
    let valid = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&valid).get("api"),
        Some(&ReconcileAction::Start)
    );
    fs::write(&path, "version: 2\ncommand: []\n")?;
    let invalid = scan_directory(directory.path(), ScanLimits::default())?;
    assert_eq!(
        tracker.apply(&invalid).get("api"),
        Some(&ReconcileAction::Keep)
    );
    assert_eq!(
        tracker.apply(&valid).get("api"),
        Some(&ReconcileAction::Keep)
    );
    Ok(())
}

/// The valid definitions of one scan.
fn definitions(scan: &ScanResult) -> BTreeMap<String, ServiceConfig> {
    scan.definitions
        .iter()
        .map(|(name, definition)| (name.clone(), definition.config.clone()))
        .collect()
}

/// Regression: anyone who can write here chooses what every service runs.
///
/// The directory validated only its type and identity, so a group- or
/// world-writable definitions directory was accepted even though the per-file
/// checks prove only that a file did not change while being read — never that
/// an untrusted principal was unable to place it.
#[test]
fn rejects_a_writable_definitions_directory() -> Result<(), Box<dyn Error>> {
    for mode in [0o775, 0o757, 0o777, 0o1777] {
        let directory = TestDirectory::new("reconcile")?;
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(mode))?;
        assert!(
            canonical_definitions_directory(directory.path()).is_err(),
            "mode {mode:o} must be rejected"
        );
        assert!(
            scan_directory(directory.path(), ScanLimits::default()).is_err(),
            "mode {mode:o} must be rejected on the scan path"
        );
    }
    Ok(())
}

/// An owner-only directory owned by the effective user stays usable.
#[test]
fn accepts_an_owner_only_definitions_directory() -> Result<(), Box<dyn Error>> {
    for mode in [0o700, 0o750, 0o755] {
        let directory = TestDirectory::new("reconcile")?;
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(mode))?;
        assert_eq!(
            canonical_definitions_directory(directory.path())?,
            fs::canonicalize(directory.path())?,
            "mode {mode:o} must be accepted"
        );
    }
    Ok(())
}
