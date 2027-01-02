//! Stops of disabled services that the manager launched, and halts of deleted ones.
//!
//! They are carried out one after another before any start is planned. What was
//! applied is recorded as soon as a stop is accepted, and removed only once a
//! halted supervisor is gone.

use std::{
    collections::BTreeMap,
    io::{self, Write},
    sync::atomic::Ordering,
};

use immortal_core::{
    config::ServiceConfig,
    control::Operation,
    reconcile::{DefinitionSnapshots, ReconcileAction},
    runtime::{RuntimeOwner, RuntimeService, supervisor_is_active},
    status::{Ownership, StatusSnapshot},
    supervisor::DesiredState,
};

use super::{
    super::{ActionError, ReconcileAction as DirectoryAction},
    OperationalState, ServiceFailure,
    errors::{MutationError, ServiceFailureKind},
    requests::{mutate, mutate_seen, status},
    waits::{is_stopped, wait_for_absence, wait_for_down},
};

#[derive(Default)]
pub(super) struct StopOutcome {
    pub(super) failures: Vec<ServiceFailure>,
    pub(super) deleted: Vec<String>,
}

pub(super) async fn apply_stops(
    action: &DirectoryAction,
    desired: &BTreeMap<String, ServiceConfig>,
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
                operational.pending.remove(&name);
                if deleting {
                    outcome.deleted.push(name);
                }
            }
            Err(MutationError::Isolated(error)) => {
                // Whatever kept it from being settled, it may be carried out.
                if !deleting {
                    operational.unanswered_stops.insert(name.clone());
                }
                outcome.failures.push(ServiceFailure::new(&name, error));
            }
            Err(MutationError::RuntimeLost(error)) => {
                return Err(ActionError::Runtime(error));
            }
        }
    }
    Ok(outcome)
}

/// What a disabled definition means for the supervisor that runs.
enum Disabling {
    /// It took the request now.
    Accepted,
    /// It had been disabled before, and its service is meant to be down.
    Settled,
    /// The service is an operator's, as the supervisor reports it.
    LeftAlone(Box<StatusSnapshot>),
}

/// Stop a service because its definition is disabled, unless an operator runs
/// it: disabling only keeps a service from starting by itself.
///
/// The supervisor knows, so nothing recorded takes part. A stop command under way
/// can still fail, and the service is then meant to be up again, so the work stays
/// owed until the service is down.
async fn disable(service: &RuntimeService) -> Result<Disabling, ServiceFailureKind> {
    let current = status(service).await?;
    match current.status {
        Some(
            seen @ StatusSnapshot {
                ownership: Ownership::Operator | Ownership::Released,
                ..
            },
        ) => Ok(Disabling::LeftAlone(Box::new(seen))),
        Some(StatusSnapshot {
            ownership: Ownership::Disabled,
            desired: DesiredState::Down,
            state,
            ..
        }) => {
            if is_stopped(state) {
                Ok(Disabling::Settled)
            } else {
                Err(ServiceFailureKind::StillStopping)
            }
        }
        Some(StatusSnapshot {
            ownership: Ownership::Manager | Ownership::Disabled,
            ..
        }) => {
            mutate_seen(service, Operation::Disable, &current).await?;
            Ok(Disabling::Accepted)
        }
        None => Err(ServiceFailureKind::Remote(current.code)),
    }
}

async fn apply_one_stop(
    action: &DirectoryAction,
    desired: &BTreeMap<String, ServiceConfig>,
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
        if desired.contains_key(name) {
            // Nothing is launched for it, so the records would only be of a
            // supervisor before the next one.
            snapshots.remove_applied(name)?;
        } else {
            // Taking the directory over removes the socket of a supervisor
            // that was killed, so status no longer lists the service.
            if directory.exists() {
                drop(RuntimeOwner::acquire(&directory)?);
            }
            snapshots.remove_applied(name)?;
        }
        // A supervisor that appears later was started by hand and is looked at
        // as such, which also records it for the next manager.
        operational.forget_service(name);
        return Ok(());
    };
    if let Some(config) = desired.get(name) {
        let disabling = disable(service).await?;
        if let Disabling::LeftAlone(seen) = &disabling
            && !is_stopped(seen.state)
            && operational
                .known
                .get(name)
                .is_some_and(|known| known.enabled)
        {
            let _ = writeln!(
                io::stderr().lock(),
                "service `{name}`: disabled, but left running: it was started by hand; \
                 stop it with immortalctl"
            );
        }
        // The accepted stop is carried out however long it takes. Recording it
        // only once it was seen to end made enabling the service again look
        // like no change, and it stayed down.
        operational.pending.remove(name);
        operational.known.insert(name.to_owned(), config.clone());
        // A failed definition write must not lose the independent observation.
        let accepted = matches!(disabling, Disabling::Accepted);
        let observed = match disabling {
            Disabling::LeftAlone(seen) if !seen.command.is_empty() => {
                operational.record_observed_command(name, seen.command, snapshots)
            }
            _ => Ok(()),
        };
        snapshots.record_applied(name, config)?;
        observed?;
        if accepted {
            wait_for_down(&action.runtime_directory, name).await?;
        }
    } else {
        mutate(service, Operation::Halt).await?;
        wait_for_absence(&action.runtime_directory, name).await?;
        snapshots.remove_applied(name)?;
        operational.forget_service(name);
    }
    Ok(())
}
