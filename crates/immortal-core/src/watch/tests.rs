use std::{error::Error, fs, os::unix::fs::symlink, path::Path, time::Duration};

use tokio::time::{Instant, interval_at, timeout};

use super::{DirectoryIdentity, ReconcileTriggers, TriggerReason};
use crate::test_directory::TestDirectory;

#[tokio::test(flavor = "current_thread")]
async fn emits_initial_then_native_full_scan_trigger() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("watch")?;
    let mut triggers = ReconcileTriggers::with_intervals(
        directory.path(),
        Duration::from_millis(10),
        Duration::from_secs(30),
    )?;
    assert_eq!(triggers.next().await.reason, TriggerReason::Initial);
    fs::write(
        directory.path().join("api.yml"),
        b"version: 2\ncommand: [/bin/true]\n",
    )?;

    let trigger = timeout(Duration::from_secs(2), triggers.next()).await?;
    assert_eq!(trigger.reason, TriggerReason::Filesystem);
    Ok(())
}

/// Regression: reading definitions scheduled another scan, so an idle
/// directory was rescanned once per debounce window.
#[tokio::test(flavor = "current_thread")]
async fn reading_definitions_does_not_trigger_another_scan() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("watch")?;
    let definition = directory.path().join("api.yml");
    fs::write(&definition, b"version: 2\ncommand: [/bin/true]\n")?;
    let mut triggers = ReconcileTriggers::with_intervals(
        directory.path(),
        Duration::from_millis(10),
        Duration::from_hours(1),
    )?;
    assert_eq!(triggers.next().await.reason, TriggerReason::Initial);
    // FSEvents may still deliver the setup write after the watch starts.
    while timeout(Duration::from_millis(500), triggers.next())
        .await
        .is_ok()
    {}

    for entry in fs::read_dir(directory.path())? {
        fs::read(entry?.path())?;
    }
    assert!(
        timeout(Duration::from_millis(500), triggers.next())
            .await
            .is_err(),
        "reading a definition must not schedule a scan"
    );

    fs::write(&definition, b"version: 2\ncommand: [/bin/false]\n")?;
    let trigger = timeout(Duration::from_secs(2), triggers.next()).await?;
    assert_eq!(trigger.reason, TriggerReason::Filesystem);
    Ok(())
}

#[tokio::test(flavor = "current_thread")]
async fn periodic_scan_does_not_depend_on_notifications() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("watch")?;
    let mut triggers = ReconcileTriggers::with_intervals(
        directory.path(),
        Duration::from_millis(2),
        Duration::from_millis(10),
    )?;
    assert_eq!(triggers.next().await.reason, TriggerReason::Initial);
    timeout(Duration::from_secs(1), async {
        while triggers.next().await.reason != TriggerReason::Periodic {}
    })
    .await?;
    Ok(())
}

#[test]
fn rejects_intervals_of_zero_or_beyond_the_clock() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("watch")?;
    assert!(
        ReconcileTriggers::with_intervals(
            directory.path(),
            Duration::ZERO,
            Duration::from_secs(30),
        )
        .is_err()
    );
    // Regression: such a time ended the manager with a panic.
    assert!(
        ReconcileTriggers::with_intervals(
            directory.path(),
            Duration::from_millis(1),
            Duration::MAX,
        )
        .is_err()
    );
    Ok(())
}

/// Regression: a dead watcher backend pegged a core inside the debounce.
///
/// A closed channel makes the receiver permanently ready, so the debounce
/// loop re-armed its deadline on every poll and spun at full processor cost
/// instead of ever completing the window. The safety interval here is far
/// beyond the timeout, so only retiring the dead arm can let the debounce
/// deadline resolve.
#[tokio::test(flavor = "current_thread")]
async fn a_lost_watcher_still_lets_the_debounce_window_close() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("watch")?;
    let mut triggers = ReconcileTriggers::with_intervals(
        directory.path(),
        Duration::from_millis(10),
        Duration::from_hours(1),
    )?;
    assert_eq!(triggers.next().await.reason, TriggerReason::Initial);
    triggers.simulate_watcher_loss();

    let trigger = timeout(Duration::from_secs(2), triggers.debounce_events(Vec::new())).await?;
    assert_eq!(trigger.reason, TriggerReason::Filesystem);
    assert!(
        trigger
            .watcher_errors
            .iter()
            .any(|error| error.contains("filesystem watcher stopped")),
        "the operator must be told notifications are gone: {:?}",
        trigger.watcher_errors
    );
    Ok(())
}

/// A watcher lost before any hint reports a recovery scan immediately.
#[tokio::test(flavor = "current_thread")]
async fn a_lost_watcher_reports_once_and_falls_back_to_periodic_scans() -> Result<(), Box<dyn Error>>
{
    let directory = TestDirectory::new("watch")?;
    let mut triggers = ReconcileTriggers::with_intervals(
        directory.path(),
        Duration::from_millis(10),
        Duration::from_hours(1),
    )?;
    assert_eq!(triggers.next().await.reason, TriggerReason::Initial);
    triggers.simulate_watcher_loss();

    let trigger = timeout(Duration::from_secs(2), triggers.next()).await?;
    assert_eq!(trigger.reason, TriggerReason::Periodic);
    assert!(
        trigger
            .watcher_errors
            .iter()
            .any(|error| error.contains("filesystem watcher stopped")),
        "the operator must be told notifications are gone: {:?}",
        trigger.watcher_errors
    );
    Ok(())
}

/// Replace the watched directory with `replace`, and prove that changes in the
/// new one are noticed without a periodic scan.
async fn prove_followed(
    directory: &Path,
    replace: impl FnOnce() -> std::io::Result<()>,
) -> Result<(), Box<dyn Error>> {
    let mut triggers = ReconcileTriggers::with_intervals(
        directory,
        Duration::from_millis(10),
        Duration::from_millis(200),
    )?;
    assert_eq!(triggers.next().await.reason, TriggerReason::Initial);
    replace()?;
    let replaced = DirectoryIdentity::of(directory)?;
    timeout(Duration::from_secs(5), async {
        while triggers.watched.as_ref() != Some(&replaced) {
            triggers.next().await;
        }
    })
    .await?;

    // No periodic scan may be what finds this one.
    triggers.periodic = interval_at(
        Instant::now() + Duration::from_hours(1),
        Duration::from_hours(1),
    );
    while timeout(Duration::from_millis(300), triggers.next())
        .await
        .is_ok()
    {}
    fs::write(directory.join("api.yml"), b"version: 2\n")?;
    let trigger = timeout(Duration::from_secs(5), triggers.next()).await?;
    assert_eq!(trigger.reason, TriggerReason::Filesystem);
    Ok(())
}

/// Regression: after the directory was created again, changes were found by
/// periodic scans only, for as long as the manager ran.
#[tokio::test(flavor = "current_thread")]
async fn a_recreated_directory_is_watched_again() -> Result<(), Box<dyn Error>> {
    let parent = TestDirectory::new("watch")?;
    let directory = parent.path().join("definitions");
    fs::create_dir(&directory)?;
    prove_followed(&directory, || {
        fs::rename(&directory, parent.path().join("old"))?;
        fs::create_dir(&directory)
    })
    .await
}

/// Regression: a link above the directory was resolved only once, so the
/// release it was switched to was never read.
#[tokio::test(flavor = "current_thread")]
async fn a_directory_below_a_switched_link_is_watched() -> Result<(), Box<dyn Error>> {
    let parent = TestDirectory::new("watch")?;
    let link = |target: &str| {
        let staged = parent.path().join("next");
        symlink(target, &staged)?;
        fs::rename(staged, parent.path().join("current"))
    };
    for release in ["v1", "v2"] {
        fs::create_dir_all(parent.path().join(release).join("definitions"))?;
    }
    link("v1")?;
    prove_followed(&parent.path().join("current/definitions"), || link("v2")).await
}

/// The loss is reported once, and periodic scans still arrive afterwards.
#[tokio::test(flavor = "current_thread")]
async fn a_lost_watcher_stops_being_reported_after_the_first_scan() -> Result<(), Box<dyn Error>> {
    let directory = TestDirectory::new("watch")?;
    let mut triggers = ReconcileTriggers::with_intervals(
        directory.path(),
        Duration::from_millis(10),
        Duration::from_millis(50),
    )?;
    assert_eq!(triggers.next().await.reason, TriggerReason::Initial);
    triggers.simulate_watcher_loss();
    let first = timeout(Duration::from_secs(2), triggers.next()).await?;
    assert_ne!(first.watcher_errors, Vec::<String>::new());

    let second = timeout(Duration::from_secs(2), triggers.next()).await?;
    assert_eq!(second.reason, TriggerReason::Periodic);
    assert!(
        second.watcher_errors.is_empty(),
        "a retired watcher must not re-report on every scan: {:?}",
        second.watcher_errors
    );
    Ok(())
}
