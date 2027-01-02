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
mod starts;
#[cfg(test)]
mod tests;
mod waits;

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use immortal_core::{
    control::{
        GenerationMatch, Operation, Request, Response, SignalScope, exchange,
        exchange_with_response_timeout,
    },
    process::{ProcessBrokerEndpoint, start_process_broker},
    reconcile::{
        DefinitionSnapshots, DesiredStateTracker, ReconcileAction, ScanLimits, ScanResult,
        SupervisorLauncher, canonical_definitions_directory, dependency_plan, scan_directory,
    },
    runtime::{RuntimeOwner, RuntimeService, discover_live, supervisor_is_active},
    shutdown::TerminationSignals,
    supervisor::DesiredState,
    watch::{DEFAULT_DEBOUNCE, ReconcileTriggers},
};
use tokio::runtime::Builder;

use self::{
    errors::{MutationError, ServiceFailureKind},
    planning::{DesiredPlan, Running, desired_plan, running_configuration},
    starts::apply_start_waves,
    waits::{wait_for_absence, wait_for_down},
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
    let directory = canonical_definitions_directory(&action.directory)?;
    if action.dry_run {
        let mut preview = PlanPreview::default();
        if action.once {
            let summary = scan_and_print(action, &directory, &mut preview)?;
            return one_shot_outcome(summary.invalid_definitions, summary.unresolvable);
        }
        return watch_dry_run(action, &directory, &mut preview).await;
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
            &directory,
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
        &directory,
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
            &directory,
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

async fn watch_dry_run(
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
struct PlanPreview {
    tracker: DesiredStateTracker,
    /// Configuration of every service the preview has started, as applied.
    applied: BTreeMap<String, immortal_core::config::ServiceConfig>,
    /// The directory that last held a definition.
    definitions: Option<String>,
}

/// What a complete scan found besides the work it planned.
struct PlanSummary {
    /// Definitions the scan rejected and skipped.
    invalid_definitions: usize,
    /// Enabled services whose requirements can never be met.
    unresolvable: Vec<ServiceFailure>,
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

#[derive(Default)]
struct OperationalState {
    known: BTreeMap<String, immortal_core::config::ServiceConfig>,
    pending: BTreeMap<String, ReconcileAction>,
    /// Services whose stop was asked for without an answer. It may still be
    /// carried out, as by a stop hook slower than the lifecycle deadline.
    unanswered_stops: BTreeSet<String>,
    /// Services whose change was reported to wait for them to run again.
    waiting: BTreeSet<String>,
    /// The directory that last held a definition.
    definitions: Option<String>,
    /// Set once TERM or INT arrived: finish what is in flight, begin no more.
    ending: Arc<AtomicBool>,
}

#[derive(Default)]
struct StopOutcome {
    failures: Vec<ServiceFailure>,
    deleted: Vec<String>,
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
    let mut scan = scan_directory(directory, ScanLimits::default())?;
    if scan.definitions.is_empty() && tracker.desired().is_empty() {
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
    scan.reject_unreachable(&action.runtime_directory);
    Ok(scan)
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
    for problem in &scan.problems {
        writeln!(io::stderr().lock(), "{problem}")?;
    }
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
            match running_configuration(name, config, service, snapshots).await {
                Ok(Running::Known(applied)) => {
                    operational.known.insert(name.clone(), *applied);
                }
                Ok(Running::AsDesired) => plan = Some(DesiredPlan::Adopt),
                Ok(Running::Unknown) => plan = Some(DesiredPlan::replace(config)),
                Ok(Running::Nothing) => {}
                Err(error) => {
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

async fn apply_stops(
    action: &DirectoryAction,
    desired: &BTreeMap<String, immortal_core::config::ServiceConfig>,
    snapshots: &DefinitionSnapshots,
    operational: &mut OperationalState,
    discovery: &immortal_core::runtime::DiscoveryResult,
) -> Result<StopOutcome, ActionError> {
    let names: Vec<String> = operational
        .pending
        .iter()
        .filter_map(|(name, pending)| (*pending == ReconcileAction::Stop).then_some(name.clone()))
        .collect();
    let mut outcome = StopOutcome::default();
    for name in names {
        if operational.ending.load(Ordering::Relaxed) {
            break;
        }
        let deleting = !desired.contains_key(&name);
        let result =
            apply_one_stop(action, desired, snapshots, operational, &name, discovery).await;
        match result {
            Ok(()) => {
                if let Some(config) = desired.get(&name) {
                    operational.known.insert(name.clone(), config.clone());
                } else {
                    operational.known.remove(&name);
                }
                operational.pending.remove(&name);
                if deleting {
                    outcome.deleted.push(name);
                }
            }
            Err(MutationError::Isolated(error)) => {
                outcome.failures.push(ServiceFailure::new(&name, error));
            }
            Err(MutationError::RuntimeLost(error)) => {
                return Err(ActionError::Runtime(error));
            }
        }
    }
    Ok(outcome)
}

async fn apply_one_stop(
    action: &DirectoryAction,
    desired: &BTreeMap<String, immortal_core::config::ServiceConfig>,
    snapshots: &DefinitionSnapshots,
    operational: &mut OperationalState,
    name: &str,
    discovery: &immortal_core::runtime::DiscoveryResult,
) -> Result<(), MutationError> {
    let Some(service) = discovery.services.get(name) else {
        let directory = action.runtime_directory.join(name);
        if supervisor_is_active(&directory)? {
            return Err(MutationError::Isolated(
                ServiceFailureKind::ActiveWithoutControl,
            ));
        }
        if !desired.contains_key(name) {
            // Taking the directory over removes the socket of a supervisor
            // that was killed, so status no longer lists the service.
            if directory.exists() {
                drop(RuntimeOwner::acquire(&directory)?);
            }
            snapshots.remove_applied(name)?;
        }
        return Ok(());
    };
    if let Some(config) = desired.get(name) {
        if let Err(error) = mutate(service, Operation::Stop).await {
            operational.unanswered_stops.insert(name.to_owned());
            return Err(error.into());
        }
        // The accepted stop is carried out however long it takes. Recording it
        // only once it was seen to end made enabling the service again look
        // like no change, and it stayed down.
        operational.pending.remove(name);
        operational.known.insert(name.to_owned(), config.clone());
        snapshots.record_applied(name, config)?;
        wait_for_down(&action.runtime_directory, name).await?;
    } else {
        mutate(service, Operation::Halt).await?;
        wait_for_absence(&action.runtime_directory, name).await?;
        snapshots.remove_applied(name)?;
    }
    Ok(())
}

impl OperationalState {
    /// Plan for a service whose last stop was not answered: ask again while it
    /// is disabled, and once it is enabled take it for stopped, as it may be.
    fn settle_unanswered_stop(
        &mut self,
        name: &str,
        config: &immortal_core::config::ServiceConfig,
        missing: bool,
    ) -> Option<DesiredPlan> {
        if missing || !self.unanswered_stops.remove(name) {
            return None;
        }
        if config.enabled
            && let Some(known) = self.known.get_mut(name)
        {
            known.enabled = false;
        }
        (!config.enabled).then(|| DesiredPlan::replace(config))
    }

    /// Forget what a disabled service ran once its supervisor is gone.
    ///
    /// Nothing is launched for it, so a supervisor that appears later was
    /// started by hand and must not be taken for one that is known.
    fn forget_ended(
        &mut self,
        action: &DirectoryAction,
        name: &str,
        snapshots: &DefinitionSnapshots,
    ) -> io::Result<()> {
        if self.known.contains_key(name)
            && !supervisor_is_active(&action.runtime_directory.join(name))?
        {
            snapshots.remove_applied(name)?;
            self.known.remove(name);
        }
        Ok(())
    }

    /// Whether a changed definition has to wait because its service is meant to
    /// stay down, as an operator or its restart policy left it.
    ///
    /// What is wanted decides, not the current state: a service that is still
    /// stopping must not be started again by the change, and one that is down
    /// only because its logger cannot run may be repaired by it.
    async fn change_waits(
        &mut self,
        name: &str,
        discovery: &immortal_core::runtime::DiscoveryResult,
    ) -> Result<bool, ServiceFailureKind> {
        let replaces = self.pending.get(name) == Some(&ReconcileAction::Restart)
            && self.known.get(name).is_some_and(|known| known.enabled);
        let Some(service) = discovery.services.get(name).filter(|_| replaces) else {
            self.waiting.remove(name);
            return Ok(false);
        };
        let down = status(service)
            .await?
            .status
            .is_some_and(|status| status.desired == DesiredState::Down);
        if !down {
            self.waiting.remove(name);
        } else if self.waiting.insert(name.to_owned()) {
            let _ = writeln!(
                io::stderr().lock(),
                "service `{name}`: the changed definition waits while the service is down; \
                 start it, or halt its supervisor to apply the change"
            );
        }
        Ok(down)
    }

    /// Record that a supervisor launched with `config` and runs it now.
    ///
    /// A launcher exits successfully only once its daemon owns the control
    /// socket, so the definition is applied whether or not the service becomes
    /// Ready in time. Recording it only after Ready made a service slower than
    /// the lifecycle deadline look unapplied, and every later scan halted and
    /// relaunched it, even once it was Ready.
    fn record_launch(
        &mut self,
        name: &str,
        config: &immortal_core::config::ServiceConfig,
        snapshots: &DefinitionSnapshots,
    ) -> Result<(), ServiceFailureKind> {
        self.pending.remove(name);
        self.known.insert(name.to_owned(), config.clone());
        snapshots.record_applied(name, config)?;
        Ok(())
    }
}

async fn status(service: &RuntimeService) -> Result<Response, ServiceFailureKind> {
    let request = Request {
        operation: Operation::Status,
        service: service.name.clone(),
        expected_generation: GenerationMatch::Any,
        scope: SignalScope::Main,
        signal: None,
    };
    let response = exchange(&service.socket, &request).await?;
    require_success(response)
}

async fn mutate(
    service: &RuntimeService,
    operation: Operation,
) -> Result<Response, ServiceFailureKind> {
    let current = status(service).await?;
    let request = Request {
        operation,
        service: service.name.clone(),
        expected_generation: current
            .generation
            .map_or(GenerationMatch::NoChild, GenerationMatch::Exact),
        scope: SignalScope::Group,
        signal: None,
    };
    // A descriptor-tracked service answers only after its hook and lifetime
    // wait, so the reply is awaited for the lifecycle budget.
    let response =
        exchange_with_response_timeout(&service.socket, &request, LIFECYCLE_TIMEOUT).await?;
    require_success(response)
}

fn require_success(response: Response) -> Result<Response, ServiceFailureKind> {
    if response.code.is_success() {
        Ok(response)
    } else {
        Err(ServiceFailureKind::Remote(response.code))
    }
}

fn scan_and_print(
    action: &DirectoryAction,
    directory: &std::path::Path,
    preview: &mut PlanPreview,
) -> Result<PlanSummary, ActionError> {
    let mut scan = scan_directory(directory, ScanLimits::default())?;
    if !preview.tracker.desired().is_empty() || !scan.definitions.is_empty() {
        scan.distrust_empty_replacement(directory, &mut preview.definitions);
    }
    scan.reject_unreachable(&action.runtime_directory);
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    Ok(write_plan(preview, scan, &mut stdout, &mut stderr)?)
}

/// Print the plan a real pass would apply and report what it would skip.
///
/// A start or restart is withheld for a service whose requirements can never
/// be met, exactly as the real pass withholds it; the service is returned in
/// the summary instead, and the action is printed by the first later scan in
/// which it is still needed and its requirements can be met. Scan problems go
/// to `stderr`.
fn write_plan(
    preview: &mut PlanPreview,
    scan: ScanResult,
    stdout: &mut impl Write,
    stderr: &mut impl Write,
) -> io::Result<PlanSummary> {
    let actions = preview.tracker.apply(&scan);
    let unresolvable = dependency_plan(preview.tracker.desired()).unresolvable;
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
        let verb = match action {
            ReconcileAction::Start => "START",
            ReconcileAction::Restart => "RESTART",
            ReconcileAction::Stop => "STOP",
            ReconcileAction::Keep => "KEEP",
        };
        writeln!(stdout, "{verb}\t{name}")?;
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
    let invalid_definitions = scan.problems.len();
    for problem in scan.problems {
        writeln!(stderr, "{problem}")?;
    }
    Ok(PlanSummary {
        invalid_definitions,
        unresolvable: unresolvable
            .into_iter()
            .map(|blocked| ServiceFailure::new(&blocked.service, blocked.reason.into()))
            .collect(),
    })
}
