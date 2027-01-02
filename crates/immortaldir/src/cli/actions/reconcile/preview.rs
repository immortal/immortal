//! The plan a dry run prints, from definitions alone.
//!
//! A preview opens no broker and touches no runtime state. It simulates what
//! successive passes would apply, with the planning of the real pass, so that it
//! withholds and orders the same actions:
//!
//! ```text
//! scan -> tracker -> plan against what was simulated so far -> print -> record
//! ```

use std::{
    collections::BTreeMap,
    io::{self, Write},
    path::Path,
    time::Duration,
};

use immortal_core::{
    config::ServiceConfig,
    reconcile::{
        DesiredStateTracker, ReconcileAction, ScanLimits, ScanResult,
        canonical_definitions_directory, dependency_plan, scan_directory,
    },
    shutdown::TerminationSignals,
    status::reported_command,
    watch::{DEFAULT_DEBOUNCE, ReconcileTriggers},
};

use super::{
    ActionError, DirectoryAction, ServiceFailure,
    errors::ServiceFailureKind,
    planning::{DesiredPlan, MovingServices, desired_plan},
    write_problems,
};

/// Print the plan of every scan until TERM or INT.
///
/// # Errors
///
/// Returns a failure to watch the directory, to receive signals, or to print.
pub(super) async fn watch_dry_run(
    action: &DirectoryAction,
    directory: &Path,
    preview: &mut PlanPreview,
) -> Result<(), ActionError> {
    let mut triggers = ReconcileTriggers::with_intervals(
        directory,
        DEFAULT_DEBOUNCE,
        Duration::from_secs(action.scan_interval_seconds),
    )?;
    let mut signals = TerminationSignals::new()?;
    loop {
        let trigger = tokio::select! {
            result = signals.recv() => {
                result?;
                return Ok(());
            }
            trigger = triggers.next() => trigger,
        };
        for error in trigger.watcher_errors {
            writeln!(io::stderr().lock(), "watcher: {error}")?;
        }
        let summary = match scan_and_print(action, directory, preview) {
            Ok(summary) => summary,
            // The directory may be back at the next scan, as for a real run.
            Err(error @ ActionError::Scan(_)) => {
                writeln!(io::stderr().lock(), "reconcile: {error}")?;
                continue;
            }
            Err(error) => return Err(error),
        };
        for failure in summary.unresolvable {
            writeln!(io::stderr().lock(), "{failure}")?;
        }
    }
}

/// What successive dry-run scans have seen and what they simulated applying.
///
/// A preview starts from an empty runtime root and assumes each action it
/// prints succeeds. It keeps the configuration each service would then be
/// running, and plans every scan against that with the real pass's own
/// [`desired_plan`]. An action it withholds is therefore not recorded as
/// applied and stays owed, and a definition changed back before its restart
/// could be scheduled needs no restart, exactly as in a real pass.
#[derive(Default)]
pub(super) struct PlanPreview {
    tracker: DesiredStateTracker,
    /// Configuration of every service the preview has started, as applied.
    pub(super) applied: BTreeMap<String, ServiceConfig>,
    /// The directory that last held a definition.
    definitions: Option<String>,
}

/// What a complete scan found besides the work it planned.
pub(super) struct PlanSummary {
    /// Definitions the scan rejected and skipped.
    pub(super) invalid_definitions: usize,
    /// Enabled services whose start is withheld.
    pub(super) unresolvable: Vec<ServiceFailure>,
}

/// Scan once and print the plan.
///
/// # Errors
///
/// Returns an unusable definitions directory or a failure to print.
pub(super) fn scan_and_print(
    action: &DirectoryAction,
    directory: &Path,
    preview: &mut PlanPreview,
) -> Result<PlanSummary, ActionError> {
    // One directory for all of it, even if a link above it is switched meanwhile.
    let directory = &canonical_definitions_directory(directory)?;
    let mut scan = scan_directory(directory, ScanLimits::default())?;
    scan.reject_unreachable(&action.runtime_directory);
    if !preview.tracker.desired().is_empty() || !scan.definitions.is_empty() {
        scan.distrust_empty_replacement(directory, &mut preview.definitions);
    }
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    Ok(write_plan(preview, &scan, &mut stdout, &mut stderr)?)
}

/// Print the plan a real pass would apply, stops first as it makes them, and
/// report what it would skip.
///
/// A start or restart is withheld for a service whose requirements can never
/// be met, exactly as the real pass withholds it; the service is returned in
/// the summary instead, and the action is printed by the first later scan in
/// which it is still needed and its requirements can be met. Scan problems go
/// to `stderr`.
pub(super) fn write_plan(
    preview: &mut PlanPreview,
    scan: &ScanResult,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> io::Result<PlanSummary> {
    let actions = preview.tracker.apply(scan);
    let unresolvable = dependency_plan(preview.tracker.desired()).unresolvable;
    let mut moving = MovingServices::default();
    for (name, config) in &preview.applied {
        if preview.tracker.is_missing(name) && preview.tracker.desired().contains_key(name) {
            moving.insert(name, reported_command(&config.command));
        }
    }
    let mut withheld = Vec::new();
    let mut after_stops = Vec::new();
    for name in actions.into_keys() {
        let desired = preview.tracker.desired().get(&name);
        let action = match desired {
            Some(config) => {
                match desired_plan(
                    preview.applied.contains_key(&name),
                    config,
                    preview.applied.get(&name),
                ) {
                    // Only an enabled service enters a start wave, so a
                    // real pass never starts or restarts a disabled one.
                    DesiredPlan::Apply(ReconcileAction::Start | ReconcileAction::Restart)
                        if !config.enabled =>
                    {
                        ReconcileAction::Keep
                    }
                    DesiredPlan::Apply(action) => action,
                    DesiredPlan::Adopt | DesiredPlan::Keep => ReconcileAction::Keep,
                }
            }
            // A confirmed deletion stops what was started and is otherwise
            // nothing to act on.
            None if preview.applied.contains_key(&name) => ReconcileAction::Stop,
            None => continue,
        };
        let gated = matches!(action, ReconcileAction::Start | ReconcileAction::Restart);
        if gated && unresolvable.iter().any(|blocked| blocked.service == name) {
            continue;
        }
        if gated && let Some(origin) = desired.and_then(|config| moving.origin(config)) {
            let kind = ServiceFailureKind::StillNamed(origin.to_owned());
            withheld.push(ServiceFailure::new(&name, kind));
            continue;
        }
        let verb = match action {
            ReconcileAction::Start => "START",
            ReconcileAction::Restart => "RESTART",
            ReconcileAction::Stop => "STOP",
            ReconcileAction::Keep => "KEEP",
        };
        let line = format!("{verb}\t{name}");
        if action == ReconcileAction::Stop {
            writeln!(stdout, "{line}")?;
        } else {
            after_stops.push(line);
        }
        match (action, desired) {
            (ReconcileAction::Keep, _) => {}
            (_, Some(config)) => {
                preview.applied.insert(name, config.clone());
            }
            (_, None) => {
                preview.applied.remove(&name);
            }
        }
    }
    for line in after_stops {
        writeln!(stdout, "{line}")?;
    }
    let invalid_definitions = scan.problems.len();
    write_problems(&scan.problems, stderr)?;
    Ok(PlanSummary {
        invalid_definitions,
        unresolvable: unresolvable
            .into_iter()
            .map(|blocked| ServiceFailure::new(&blocked.service, blocked.reason.into()))
            .chain(withheld)
            .collect(),
    })
}
