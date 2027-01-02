//! Launches of supervisors, in dependency order and bounded batches.
//!
//! A replaced service is down from the halt of its supervisor until the launch
//! of the next, so everything that can fail or take time is done outside of
//! that window:
//!
//! ```text
//! plan and stage every launch of the batch
//!   -> launch the services that are not running, side by side
//!   -> for each running one: halt, wait for its lock, publish, launch
//!   -> confirm all of them
//! ```
//!
//! One slow stop therefore costs no other service its uptime, and a request to
//! end is honoured between two replacements: nothing is halted that will not
//! be launched again.

use std::{
    collections::BTreeMap,
    io::{self, Write},
    sync::atomic::Ordering,
};

use immortal_core::{
    config::ServiceConfig,
    control::Operation,
    executor::{check_commands, check_replacement},
    reconcile::{
        DefinitionSnapshots, LauncherError, ReconcileAction, StagedSnapshot, SupervisorLaunch,
        SupervisorLauncher, check_supervisor_binary,
    },
    runtime::{DiscoveryResult, RuntimeService, discover_live, supervisor_is_active},
};
use tokio::time::Instant;

use super::{
    ActionError, DirectoryAction, LIFECYCLE_TIMEOUT, OperationalState, ServiceFailure,
    errors::{MutationError, ServiceFailureKind},
    planning::launch_form,
    requests::mutate,
    waits::{confirm_started, unmet_requirement, wait_for_absence},
};

/// A launch with nothing left to do before the old supervisor may end.
struct PlannedLaunch<'a> {
    name: &'a str,
    config: &'a ServiceConfig,
    staged: StagedSnapshot,
    /// The supervisor to end first.
    replaces: Option<&'a RuntimeService>,
}

/// What a batch has launched, and what went wrong with single services.
#[derive(Default)]
struct BatchProgress<'a> {
    launched: Vec<(&'a str, Instant)>,
    failures: Vec<ServiceFailure>,
}

impl BatchProgress<'_> {
    /// Keep a failure with its service, or end the pass when the runtime root
    /// itself is lost.
    fn isolate(&mut self, name: &str, error: MutationError) -> Result<(), ActionError> {
        match error {
            MutationError::Isolated(error) => {
                self.failures.push(ServiceFailure::new(name, error));
                Ok(())
            }
            MutationError::RuntimeLost(error) => Err(ActionError::Runtime(error)),
        }
    }
}

/// The parts of one pass every launch needs.
struct Launching<'a> {
    action: &'a DirectoryAction,
    snapshots: &'a DefinitionSnapshots,
    operational: &'a mut OperationalState,
    launcher: &'a mut SupervisorLauncher,
}

/// Start or replace every pending service, wave by wave.
///
/// # Errors
///
/// Returns an error when the runtime root or the launcher broker is lost.
pub(super) async fn apply_start_waves(
    action: &DirectoryAction,
    desired: &BTreeMap<String, ServiceConfig>,
    snapshots: &DefinitionSnapshots,
    operational: &mut OperationalState,
    launcher: &mut SupervisorLauncher,
    waves: Vec<Vec<String>>,
) -> Result<Vec<ServiceFailure>, ActionError> {
    let mut launching = Launching {
        action,
        snapshots,
        operational,
        launcher,
    };
    let mut failures = Vec::new();
    for wave in waves {
        for chunk in wave.chunks(action.launch_concurrency.get()) {
            if launching.operational.ending.load(Ordering::Relaxed) {
                return Ok(failures);
            }
            let candidates = chunk
                .iter()
                .filter_map(|name| desired.get_key_value(name))
                .map(|(name, config)| (name.as_str(), config));
            failures.extend(launching.apply_batch(candidates).await?);
        }
    }
    Ok(failures)
}

impl Launching<'_> {
    async fn apply_batch<'a>(
        &mut self,
        candidates: impl Iterator<Item = (&'a str, &'a ServiceConfig)>,
    ) -> Result<Vec<ServiceFailure>, ActionError> {
        let discovery = discover_live(&self.action.runtime_directory)?;
        let mut progress = BatchProgress::default();
        let (mut replacements, mut starts) = (Vec::new(), Vec::new());
        for (name, config) in candidates {
            match self.plan_launch(name, config, &discovery).await {
                Ok(Some(launch)) if launch.replaces.is_some() => replacements.push(launch),
                Ok(Some(launch)) => starts.push(launch),
                Ok(None) => {}
                Err(error) => progress.isolate(name, error)?,
            }
        }
        self.launch(starts, &mut progress).await?;
        for replacement in replacements {
            if self.operational.ending.load(Ordering::Relaxed) {
                break;
            }
            // An operator may have stopped this service while an earlier one
            // of the batch was ending.
            match self
                .operational
                .change_waits(replacement.name, &discovery)
                .await
            {
                Ok(false) => {}
                Ok(true) => continue,
                Err(error) => {
                    progress.isolate(replacement.name, error.into())?;
                    continue;
                }
            }
            match self.end_replaced(&replacement).await {
                Ok(()) => self.launch(vec![replacement], &mut progress).await?,
                Err(error) => progress.isolate(replacement.name, error)?,
            }
        }
        for (name, launched) in std::mem::take(&mut progress.launched) {
            let started = confirm_started(
                &self.action.runtime_directory,
                name,
                launched + LIFECYCLE_TIMEOUT,
                &self.operational.ending,
            );
            if let Err(error) = started.await {
                // Whatever runs there now is looked at as at first sight.
                if matches!(
                    error,
                    MutationError::Isolated(ServiceFailureKind::SupervisorEnded)
                ) {
                    self.operational.known.remove(name);
                }
                progress.isolate(name, error)?;
            }
        }
        Ok(progress.failures)
    }

    /// Decide whether `name` is launched now, and prepare all of it that does
    /// not need the running supervisor to end.
    async fn plan_launch<'a>(
        &mut self,
        name: &'a str,
        config: &'a ServiceConfig,
        discovery: &'a DiscoveryResult,
    ) -> Result<Option<PlannedLaunch<'a>>, MutationError> {
        let pending = self.operational.pending.get(name).copied();
        if !matches!(
            pending,
            Some(ReconcileAction::Start | ReconcileAction::Restart)
        ) || self.operational.change_waits(name, discovery).await?
        {
            return Ok(None);
        }
        if let Some(requirement) = unmet_requirement(config, discovery).await? {
            return Err(ServiceFailureKind::RequirementNotReady(requirement).into());
        }
        let replaces = discovery.services.get(name);
        if replaces.is_none() && supervisor_is_active(&self.action.runtime_directory.join(name))? {
            return Err(ServiceFailureKind::ActiveWithoutControl.into());
        }
        if replaces.is_some()
            && pending == Some(ReconcileAction::Start)
            && self.operational.known.get(name) == Some(config)
        {
            self.operational.pending.remove(name);
            return Ok(None);
        }
        check_supervisor_binary(&self.action.supervisor_binary)
            .map_err(ServiceFailureKind::Launcher)?;
        if replaces.is_some() {
            check_replacement(config)?;
        } else {
            check_commands(config)?;
        }
        Ok(Some(PlannedLaunch {
            name,
            config,
            staged: self.snapshots.stage(name, &launch_form(config))?,
            replaces,
        }))
    }

    async fn end_replaced(&self, launch: &PlannedLaunch<'_>) -> Result<(), MutationError> {
        if let Some(service) = launch.replaces {
            mutate(service, Operation::Halt).await?;
            wait_for_absence(&self.action.runtime_directory, launch.name).await?;
        }
        Ok(())
    }

    /// Publish and launch services that have no supervisor now.
    ///
    /// The old supervisor of a replaced service has ended, so a snapshot that
    /// cannot be given its name is launched from where it was staged: the
    /// service comes back first, and the failure is reported after.
    ///
    /// Every supervisor that launched runs its new definition from now on, so
    /// all of them are recorded before any Ready wait: an interrupted scan then
    /// never relaunches a supervisor that already runs what it should.
    async fn launch<'a>(
        &mut self,
        launches: Vec<PlannedLaunch<'a>>,
        progress: &mut BatchProgress<'a>,
    ) -> Result<(), ActionError> {
        let mut submitted = Vec::with_capacity(launches.len());
        let mut specifications = Vec::with_capacity(launches.len());
        for mut launch in launches {
            let published = launch.staged.publish();
            let runtime_directory = self.action.runtime_directory.join(launch.name);
            let snapshot = launch.staged.path().to_owned();
            specifications.push(SupervisorLaunch::new(snapshot, runtime_directory));
            submitted.push((launch, published));
        }
        let outcomes = self
            .launcher
            .launch_batch(
                &self.action.supervisor_binary,
                specifications,
                self.action.launch_concurrency,
                |remaining, waited| {
                    let _ = writeln!(
                        io::stderr().lock(),
                        "reconcile: still waiting for {remaining} supervisor launches after {} s",
                        waited.as_secs()
                    );
                },
            )
            .await
            .map_err(ActionError::Launcher)?;
        if submitted.len() != outcomes.len() {
            return Err(ActionError::Launcher(LauncherError::OperatingSystem(
                io::Error::other("launch batch outcome count mismatch"),
            )));
        }
        // A staged snapshot is removed with its launch, which has read it now.
        for ((launch, published), outcome) in submitted.into_iter().zip(outcomes) {
            let (name, config) = (launch.name, launch.config);
            if let Err(error) = published {
                progress.isolate(name, error.into())?;
            }
            let recorded = match outcome {
                Ok(()) => {
                    self.operational
                        .record_launch(name, config, &launch.staged, self.snapshots)
                }
                Err(error) => Err(ServiceFailureKind::Launcher(error.into())),
            };
            match recorded {
                Ok(()) => progress.launched.push((name, Instant::now())),
                Err(error) => progress.isolate(name, error.into())?,
            }
        }
        Ok(())
    }
}
