//! Directory scans and operational reconciliation.
//!
//! Each trigger performs a complete scan, updates one owned desired-state
//! tracker, validates live runtime entries, then applies generation-bound
//! control mutations and checked launches. Launch snapshots, last-applied
//! state, and bounded deletion confirmations survive `immortaldir` restarts;
//! PID files never participate in identity. Tracker state is checkpointed
//! before mutations, and a confirmed deletion is acknowledged only after the
//! supervisor and applied snapshot are gone. The launcher broker is created by
//! this handler before Tokio and moved into this single-owner loop, so no shared
//! mutable lifecycle state is needed.
//! Service-local failures remain typed and pending while unrelated work
//! continues; loss of the runtime root or broker still fails the loop closed.
//! A one-shot pass, real or dry, completes its independent work and then
//! fails when a definition was invalid or a service could not be scheduled, so
//! its exit status can gate a migration; the continuous loop only reports
//! them. A dry run withholds the same starts the real pass would.
//! TERM or INT is observed while idle or during reconciliation. A mutation in
//! flight still reaches its safe boundary, no further one is begun, and then the
//! launcher broker is shut down and reaped; the next start finishes the work. A
//! one-shot pass ended that way fails, because its work is not done.
//! One manager at a time may reconcile a runtime root, so a lock is held for as
//! long as this one runs.

mod errors;
mod planning;
mod preview;
mod requests;
mod starts;
mod state;
mod stops;
#[cfg(test)]
mod tests;
mod waits;

use std::{
    io::{self, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use immortal_core::{
    config::ServiceConfig,
    process::{ProcessBrokerEndpoint, start_process_broker},
    reconcile::{
        DefinitionSnapshots, DesiredStateTracker, ReconcileAction, ScanLimits, ScanProblem,
        ScanProblemKind, ScanResult, SupervisorLauncher, canonical_definitions_directory,
        dependency_plan, scan_directory,
    },
    runtime::{RuntimeService, discover_live},
    shutdown::TerminationSignals,
    watch::{DEFAULT_DEBOUNCE, ReconcileTriggers},
};
use tokio::runtime::Builder;

use self::{
    errors::ServiceFailureKind,
    planning::{DesiredPlan, Running, desired_plan, running_configuration},
    preview::{PlanPreview, scan_and_print, watch_dry_run},
    requests::status,
    starts::apply_start_waves,
    state::OperationalState,
    stops::apply_stops,
};
use super::{ActionError, ReconcileAction as DirectoryAction};

pub use self::errors::ServiceFailure;

const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(15);
const LIFECYCLE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Create process infrastructure in safe order and execute reconciliation.
///
/// # Errors
///
/// Returns an error when broker or runtime initialization fails, or when
/// reconciliation fails.
pub fn execute(action: &DirectoryAction) -> Result<(), ActionError> {
    let endpoint = if action.dry_run {
        None
    } else {
        Some(start_process_broker().map_err(ActionError::Broker)?)
    };
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(ActionError::RuntimeInitialization)?;
    runtime.block_on(execute_with_endpoint(action, endpoint))
}

/// Execute reconciliation with an already-created process broker endpoint.
///
/// # Errors
///
/// Returns an error when definitions/runtime state is unsafe, dependency
/// planning fails, a checked launch or generation-bound mutation fails, a
/// lifecycle deadline expires, watcher/output I/O fails, or operational mode
/// lacks its pre-Tokio broker. A one-shot pass, real or dry, also returns
/// [`ActionError::Partial`] for a service that cannot be scheduled and
/// otherwise [`ActionError::InvalidDefinitions`] when the scan skipped an
/// invalid definition; both are reported after the independent work is done.
pub async fn execute_with_endpoint(
    action: &DirectoryAction,
    endpoint: Option<ProcessBrokerEndpoint>,
) -> Result<(), ActionError> {
    // Checked here, but resolved again by every scan: a link above it may be
    // switched to another release while this runs.
    let _ = canonical_definitions_directory(&action.directory)?;
    let directory = action.directory.as_path();
    if action.dry_run {
        let mut preview = PlanPreview::default();
        if action.once {
            let summary = scan_and_print(action, directory, &mut preview)?;
            return one_shot_outcome(summary.invalid_definitions, summary.unresolvable);
        }
        return watch_dry_run(action, directory, &mut preview).await;
    }

    let endpoint = endpoint.ok_or(ActionError::MissingBroker)?;
    // An absent or unsafe root is a configuration error, told apart from I/O.
    let _ = discover_live(&action.runtime_directory)?;
    let snapshots = DefinitionSnapshots::open(&action.runtime_directory)?;
    // The broker was forked before this, so nothing that is launched keeps
    // the lock after this manager.
    let sole_manager = snapshots.lock().map_err(|error| match error.kind() {
        io::ErrorKind::WouldBlock => ActionError::AlreadyManaged(action.runtime_directory.clone()),
        _ => ActionError::Io(error),
    })?;
    let (mut tracker, problems) = snapshots.load_tracker()?;
    for problem in problems {
        writeln!(io::stderr().lock(), "recorded state: {problem}")?;
    }
    let mut signals = TerminationSignals::new()?;
    let mut launcher = SupervisorLauncher::connect(endpoint).await?;
    let mut operational = OperationalState {
        definitions: snapshots.load_directory()?,
        ..OperationalState::default()
    };
    if action.once {
        let ending = Arc::clone(&operational.ending);
        let pass = scan_and_apply(
            action,
            directory,
            &snapshots,
            &mut tracker,
            &mut operational,
            &mut launcher,
        );
        let (outcome, termination) = run_to_safe_boundary(pass, &mut signals, &ending).await;
        let result = outcome
            .and_then(|invalid_definitions| one_shot_outcome(invalid_definitions, Vec::new()))
            .and_then(|()| match termination {
                None => Ok(()),
                Some(Ok(())) => Err(ActionError::Interrupted),
                Some(Err(error)) => Err(error.into()),
            });
        return finish_launcher(launcher, result).await;
    }

    let mut triggers = ReconcileTriggers::with_intervals(
        directory,
        DEFAULT_DEBOUNCE,
        Duration::from_secs(action.scan_interval_seconds),
    )?;
    loop {
        let trigger = tokio::select! {
            result = signals.recv() => {
                return finish_launcher(launcher, result.map_err(ActionError::from)).await;
            }
            trigger = triggers.next() => trigger,
        };
        for error in trigger.watcher_errors {
            writeln!(io::stderr().lock(), "watcher: {error}")?;
        }
        if !sole_manager.is_current() {
            let lost = ActionError::StateLost(action.runtime_directory.clone());
            return finish_launcher(launcher, Err(lost)).await;
        }
        let ending = Arc::clone(&operational.ending);
        let pass = scan_and_apply(
            action,
            directory,
            &snapshots,
            &mut tracker,
            &mut operational,
            &mut launcher,
        );
        let (reconciliation, termination) = run_to_safe_boundary(pass, &mut signals, &ending).await;
        match reconciliation {
            Ok(_invalid_definitions) => {}
            Err(error @ (ActionError::Launcher(_) | ActionError::Runtime(_))) => {
                return finish_launcher(launcher, Err(error)).await;
            }
            Err(error) => writeln!(io::stderr().lock(), "reconcile: {error}")?,
        }
        if let Some(termination) = termination {
            return finish_launcher(launcher, termination.map_err(ActionError::from)).await;
        }
    }
}

/// Run `pass` to its end, and once TERM or INT arrives have it begin no more.
///
/// Returns its result and, when a signal arrived, the outcome of waiting for it.
async fn run_to_safe_boundary<P: Future>(
    pass: P,
    signals: &mut TerminationSignals,
    ending: &AtomicBool,
) -> (P::Output, Option<io::Result<()>>) {
    tokio::pin!(pass);
    tokio::select! {
        result = &mut pass => (result, None),
        termination = signals.recv() => {
            ending.store(true, Ordering::Relaxed);
            (pass.await, Some(termination))
        }
    }
}

async fn finish_launcher(
    launcher: SupervisorLauncher,
    result: Result<(), ActionError>,
) -> Result<(), ActionError> {
    let shutdown = launcher.shutdown().await.map_err(ActionError::from);
    match (result, shutdown) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), _) | (Ok(()), Err(error)) => Err(error),
    }
}

/// Turn a finished one-shot pass into its exit result.
///
/// A service failure takes precedence, as it always has; an otherwise clean
/// pass still fails when it skipped an invalid definition.
fn one_shot_outcome(
    invalid_definitions: usize,
    failures: Vec<ServiceFailure>,
) -> Result<(), ActionError> {
    if !failures.is_empty() {
        return Err(ActionError::Partial(failures));
    }
    if invalid_definitions > 0 {
        return Err(ActionError::InvalidDefinitions(invalid_definitions));
    }
    Ok(())
}

/// Scan the definitions and remember the directory that holds them, so that an
/// empty one in its place is not taken for their deletion.
fn scan_definitions(
    action: &DirectoryAction,
    directory: &Path,
    snapshots: &DefinitionSnapshots,
    tracker: &DesiredStateTracker,
    operational: &mut OperationalState,
) -> Result<ScanResult, ActionError> {
    // One directory for all of it, even if a link above it is switched meanwhile.
    let directory = &canonical_definitions_directory(directory)?;
    let mut scan = scan_directory(directory, ScanLimits::default())?;
    // A definition that cannot be used is no proof of where the others are.
    scan.reject_unreachable(&action.runtime_directory);
    if scan.definitions.is_empty() && !tracker.knows_services() {
        // There is no service an empty directory could delete.
        return Ok(scan);
    }
    // Services are known, so a definition was found once. Without a usable
    // record nothing says that it was in this directory.
    let known = operational.definitions.get_or_insert_default().clone();
    scan.distrust_empty_replacement(directory, &mut operational.definitions);
    if let Some(current) = &operational.definitions
        && known != *current
    {
        snapshots.record_directory(current)?;
    }
    Ok(scan)
}

/// Learn what a service runs that this manager has not seen yet, and decide
/// where comparing the definition with it is not enough.
///
/// Whether a disabled service is to be stopped only its supervisor can tell, so
/// the stop is always planned, and the records serve to report it.
async fn first_sight(
    name: &str,
    config: &ServiceConfig,
    service: Option<&RuntimeService>,
    action: &DirectoryAction,
    snapshots: &DefinitionSnapshots,
    operational: &mut OperationalState,
) -> Result<Option<DesiredPlan>, ServiceFailureKind> {
    operational.damaged.remove(name);
    if !config.enabled {
        if let Ok(Some(applied)) = snapshots.load_applied(name)
            && applied.enabled
        {
            operational.known.insert(name.to_owned(), applied);
        }
        return Ok(Some(DesiredPlan::replace(config)));
    }
    let running =
        running_configuration(name, config, service, &action.runtime_directory, snapshots).await?;
    Ok(match running {
        Running::Known(applied) => {
            operational.known.insert(name.to_owned(), *applied);
            None
        }
        Running::AsDesired => Some(DesiredPlan::Adopt),
        Running::Unknown => Some(DesiredPlan::replace(config)),
        Running::Damaged => {
            operational.damaged.insert(name.to_owned());
            Some(DesiredPlan::replace(config))
        }
        Running::Nothing => None,
    })
}

/// Apply one complete scan and return how many definitions it skipped as
/// invalid, or the isolated service failures as [`ActionError::Partial`].
async fn scan_and_apply(
    action: &DirectoryAction,
    directory: &Path,
    snapshots: &DefinitionSnapshots,
    tracker: &mut DesiredStateTracker,
    operational: &mut OperationalState,
    launcher: &mut SupervisorLauncher,
) -> Result<usize, ActionError> {
    let scan = scan_definitions(action, directory, snapshots, tracker, operational)?;
    let invalid_definitions = scan.problems.len();
    write_problems(&scan.problems, &mut io::stderr().lock())?;
    for (name, planned) in tracker.apply(&scan) {
        if planned != ReconcileAction::Keep {
            operational.pending.insert(name, planned);
        }
    }
    snapshots.record_tracker(tracker)?;
    let desired = tracker.desired();
    let discovery = discover_live(&action.runtime_directory)?;
    report_discovery_problems(&discovery)?;
    let mut failures = Vec::new();

    for (name, config) in desired {
        let service = discovery.services.get(name);
        if !config.enabled
            && service.is_none()
            && let Err(error) = operational.forget_ended(action, name, snapshots)
        {
            failures.push(ServiceFailure::new(name, error.into()));
            continue;
        }
        let mut plan = operational.settle_unanswered_stop(name, config, tracker.is_missing(name));
        if !operational.known.contains_key(name) {
            match first_sight(name, config, service, action, snapshots, operational).await {
                Ok(decided) => plan = decided.or(plan),
                // What the scan alone proposed must not be done blindly.
                Err(error) => {
                    operational.pending.remove(name);
                    failures.push(ServiceFailure::new(name, error));
                    continue;
                }
            }
        }
        let plan = plan
            .unwrap_or_else(|| desired_plan(service.is_some(), config, operational.known.get(name)))
            .while_defined(!tracker.is_missing(name));
        match plan {
            DesiredPlan::Apply(planned) => {
                operational.pending.insert(name.clone(), planned);
            }
            DesiredPlan::Adopt => match snapshots.record_applied(name, config) {
                Ok(()) => {
                    operational.known.insert(name.clone(), config.clone());
                    operational.pending.remove(name);
                    operational.waiting.remove(name);
                }
                Err(error) => failures.push(ServiceFailure::new(name, error.into())),
            },
            DesiredPlan::Keep => {
                operational.pending.remove(name);
                operational.waiting.remove(name);
            }
        }
    }

    // Stops drain before start planning so a broken dependency graph can never
    // strand a deletion; the graph is then computed from the post-stop desired
    // set.
    let stopped = apply_stops(action, desired, snapshots, operational, &discovery).await?;
    failures.extend(stopped.failures);
    if !stopped.deleted.is_empty() {
        for name in stopped.deleted {
            tracker.acknowledge_deletion(&name);
        }
        snapshots.record_tracker(tracker)?;
    }
    failures.extend(
        operational
            .withhold_moved(action, tracker, &discovery, snapshots)
            .await,
    );
    let desired = tracker.desired();
    let plan = dependency_plan(desired);
    for unresolvable in plan.unresolvable {
        operational.pending.remove(&unresolvable.service);
        failures.push(ServiceFailure::new(
            &unresolvable.service,
            unresolvable.reason.into(),
        ));
    }
    failures.extend(
        apply_start_waves(
            action,
            desired,
            snapshots,
            operational,
            launcher,
            plan.waves,
        )
        .await?,
    );
    if failures.is_empty() {
        Ok(invalid_definitions)
    } else {
        Err(ActionError::Partial(failures))
    }
}

fn report_discovery_problems(
    discovery: &immortal_core::runtime::DiscoveryResult,
) -> Result<(), ActionError> {
    let mut diagnostics = io::stderr().lock();
    for problem in &discovery.problems {
        writeln!(
            diagnostics,
            "{}: ignored runtime entry: {}",
            problem.path.display(),
            problem.kind
        )?;
    }
    Ok(())
}

/// Name at most this many definitions beyond the limit; the rest are counted.
const NAMED_BEYOND_LIMIT: usize = 16;

/// Print every scan problem, and of the definitions beyond the limit a few.
///
/// The scan itself returns all of them, because a service that already runs is
/// kept while its definition is only skipped.
fn write_problems(problems: &[ScanProblem], output: &mut impl Write) -> io::Result<()> {
    let mut beyond = 0_usize;
    for problem in problems {
        if matches!(problem.kind, ScanProblemKind::DefinitionLimit) {
            beyond = beyond.saturating_add(1);
            if beyond > NAMED_BEYOND_LIMIT {
                continue;
            }
        }
        writeln!(output, "{problem}")?;
    }
    match beyond.saturating_sub(NAMED_BEYOND_LIMIT) {
        0 => Ok(()),
        more => writeln!(output, "{more} more definitions beyond the limit; skipped"),
    }
}
