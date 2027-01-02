//! Bounded waits for a service and for what it requires.
//!
//! A pass asks a supervisor for its status until the service reaches the
//! state the mutation aims for. A start also ends when it can no longer
//! become Ready: a short job may run and finish between two polls, and a
//! supervisor that gave up will not recover by being watched. Both are decided
//! from the published status, so nothing here waits out a deadline for an
//! outcome that is already known.

#[cfg(test)]
mod tests;

use std::{
    io::{self, Write},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use immortal_core::{
    config::ServiceConfig,
    runtime::{DiscoveryResult, discover_live, supervisor_is_active},
    status::{Ownership, ServiceState, StartEnd, StatusSnapshot},
    supervisor::DesiredState,
};
use tokio::time::{Instant, sleep, timeout};

use super::{
    LIFECYCLE_POLL_INTERVAL, LIFECYCLE_TIMEOUT,
    errors::{MutationError, ServiceFailureKind, StartBlocker},
    requests::status,
};

/// Wait for a launched supervisor's service to start, then announce `APPLIED`.
///
/// Ready is the goal; a job that already ran to its end reached it unseen. A
/// service still not Ready at the lifecycle deadline is reported as an
/// isolated failure; it keeps running and is not relaunched. A supervisor that
/// has ended meanwhile is reported at once. The state is
/// looked at once even past the deadline, which a whole batch shares. Once the
/// manager is `ending`, the wait is given up without a verdict.
pub(super) async fn confirm_started(
    root: &Path,
    name: &str,
    deadline: Instant,
    ending: &AtomicBool,
) -> Result<(), MutationError> {
    // Each poll says what currently keeps the start from becoming ready, so a
    // timeout can report that instead of only the elapsed deadline.
    let mut blocker = None;
    loop {
        let current = observe(root, name).await?;
        // The launched one has ended, and an operator has started another.
        if current
            .as_ref()
            .is_some_and(|current| current.ownership == Ownership::Operator)
        {
            return Err(ServiceFailureKind::SupervisorEnded.into());
        }
        blocker = StartBlocker::observe(blocker, current.as_ref());
        if let Some(current) = &current
            && let Some(outcome) = start_outcome(current, blocker)
        {
            outcome?;
            break;
        }
        // It held its lock before its launch was reported, and keeps it until it
        // has ended. The next scan can launch another one.
        if current.is_none() && !supervisor_is_active(&root.join(name))? {
            return Err(ServiceFailureKind::SupervisorEnded.into());
        }
        if ending.load(Ordering::Relaxed) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(ServiceFailureKind::LifecycleTimeout(blocker).into());
        }
        sleep(LIFECYCLE_POLL_INTERVAL).await;
    }
    writeln!(io::stdout().lock(), "APPLIED\t{name}")?;
    Ok(())
}

/// Decide a start of a new supervisor, whose start counter began at zero, or
/// return `None` while it may still become Ready.
pub(super) fn start_outcome(
    status: &StatusSnapshot,
    blocker: Option<StartBlocker>,
) -> Option<Result<(), ServiceFailureKind>> {
    let given_up = match (status.state, status.start_ended(0)) {
        (ServiceState::Ready, _) | (_, Some(StartEnd::Ran)) => return Some(Ok(())),
        (ServiceState::Failed, _) | (_, Some(StartEnd::NeverStarted)) => true,
        // It is launched to be up, so somebody has stopped it since.
        (ServiceState::Down, None) => status.desired == DesiredState::Down,
        _ => false,
    };
    given_up.then_some(Err(ServiceFailureKind::StartAbandoned {
        state: status.state,
        last_result: status.last_result,
        blocker,
    }))
}

/// Wait for a disabled service to have no process, or to be an operator's, who
/// started it again meanwhile.
///
/// One that had given up before the stop stays `failed`, which is as good.
pub(super) async fn wait_for_down(root: &Path, name: &str) -> Result<(), MutationError> {
    timeout(LIFECYCLE_TIMEOUT, async {
        loop {
            let stopped = match observe(root, name).await? {
                Some(current) => {
                    is_stopped(current.state)
                        || matches!(current.ownership, Ownership::Released | Ownership::Operator)
                }
                // It may have lost its socket only, and its service still runs.
                None => !supervisor_is_active(&root.join(name))?,
            };
            if stopped {
                return Ok(());
            }
            sleep(LIFECYCLE_POLL_INTERVAL).await;
        }
    })
    .await
    .map_err(|_| MutationError::Isolated(ServiceFailureKind::LifecycleTimeout(None)))?
}

/// Whether a stop has nothing left to do in `state`.
pub(super) const fn is_stopped(state: ServiceState) -> bool {
    matches!(
        state,
        ServiceState::Down | ServiceState::Failed | ServiceState::Exited
    )
}

/// Wait until a halted supervisor has released its lock, its last act.
pub(super) async fn wait_for_absence(root: &Path, name: &str) -> Result<(), MutationError> {
    let directory = root.join(name);
    timeout(LIFECYCLE_TIMEOUT, async {
        loop {
            discover_live(root).map_err(MutationError::RuntimeLost)?;
            if !supervisor_is_active(&directory)? {
                return Ok::<(), MutationError>(());
            }
            sleep(LIFECYCLE_POLL_INTERVAL).await;
        }
    })
    .await
    .map_err(|_| MutationError::Isolated(ServiceFailureKind::LifecycleTimeout(None)))?
}

async fn observe(root: &Path, name: &str) -> Result<Option<StatusSnapshot>, MutationError> {
    let discovery = discover_live(root).map_err(MutationError::RuntimeLost)?;
    match discovery.services.get(name) {
        Some(service) => Ok(status(service).await?.status),
        None => Ok(None),
    }
}

/// Find the first requirement of `config` that does not yet allow its start.
///
/// # Errors
///
/// Returns the failure to ask a required service for its status.
pub(super) async fn unmet_requirement(
    config: &ServiceConfig,
    discovery: &DiscoveryResult,
) -> Result<Option<String>, ServiceFailureKind> {
    for name in &config.requires {
        let met = match discovery.services.get(name) {
            Some(service) => status(service)
                .await?
                .status
                .is_some_and(|status| requirement_met(&status)),
            None => false,
        };
        if !met {
            return Ok(Some(name.clone()));
        }
    }
    Ok(None)
}

/// Whether a required service is Ready, or is a job that finished successfully.
///
/// A service an operator stopped, or whose last run failed, provides nothing.
pub(super) fn requirement_met(status: &StatusSnapshot) -> bool {
    status.state == ServiceState::Ready || (status.state == ServiceState::Down && status.completed)
}
