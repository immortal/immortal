//! Child reaping and containment-guard disarming.
//!
//! [`collect_child_events`]/[`forward_child_events`] drain every pending
//! `SIGCHLD`-driven wait, correlating each reaped process against its owning
//! generation or containment guard: a guard that *exits* while its generation
//! is still owned is a containment failure (group kill requires a remaining
//! verified member leader's pin), while an
//! ordinary workload exit removes bookkeeping after releasing its guard. A
//! foreground reap disarms only after an acknowledged kill or ESRCH; failed or
//! skipped kills close the guard fail-closed so remaining members are killed.
//! Waits also report job-control stops and resumes, which change no ownership.
//! Both guard-release paths reconcile the same checked process-ownership entry.
//! A release that fails only because the helper was slow or already gone is
//! not a broker fault (`guard_release`), so a slow machine never ends the
//! broker and every service with it.
//!
//! When the broker holds the child-subreaper role, orphaned descendants of the
//! supervised subtree also reparent to it; [`collect_child_events`] reaps those
//! adopted orphans for hygiene without ever forwarding a workload event. An
//! unowned reap while the role is absent remains a fatal ownership violation.
//!
//! How a group is signalled, and what pins it meanwhile, is `group_signal`'s
//! concern. A group the broker stops owning without a pin, such as a descriptor
//! group whose guard exits, is retired without any signal. Each drain ends with
//! a prune pass, so shutdown and supervisor-loss cleanup can wait for those
//! groups to empty instead of exiting while a member remains.

use std::collections::BTreeMap;
use std::io;
use std::time::Instant;

use tokio::io::AsyncWrite;

use super::group_signal::{GroupPin, kill_and_retire, kill_live_group, pinned_by_another};
use crate::supervisor::Generation;

use self::guard_release::release_guard;
use super::error::{ProcessBrokerError, ProcessBrokerErrorKind};
use super::logging::BrokerLogging;
use super::retiring::RetiringGroups;
use super::state::{BrokerGeneration, BrokerOwnedProcess, BrokerRuntimeState, LifetimeState};
use super::wire::write_event;
use super::{
    BrokerEvent, ChildEvent, ProcessGroupGuard, ProcessGroupId, ProcessId, reap_any_event,
};

mod guard_release;

pub(super) use self::guard_release::{GuardRelease, collect_closed_helper};

/// Drain every pending reap and forward the resulting workload events.
///
/// # Errors
///
/// Returns a reap, ownership, or event-write failure.
pub(super) async fn forward_child_events<W>(
    writer: &mut W,
    state: &mut BrokerRuntimeState,
) -> Result<(), ProcessBrokerError>
where
    W: AsyncWrite + Unpin,
{
    for event in collect_child_events(state)? {
        write_event(writer, &event).await?;
    }
    Ok(())
}

/// Drain every pending reap, then release retired groups which have drained.
///
/// # Errors
///
/// Returns a reap or ownership failure.
pub(super) fn collect_child_events(
    state: &mut BrokerRuntimeState,
) -> Result<Vec<BrokerEvent>, ProcessBrokerError> {
    let mut events = Vec::new();
    while let Some(event) = next_reaped_event()? {
        let process = event.pid();
        let Some(owned) = state.processes.get(&process).copied() else {
            reap_unowned(process, event, &mut state.detached, state.subreaper_active)?;
            continue;
        };
        if event.is_terminal() {
            state.processes.remove(&process);
        }
        if let Some(event) = correlate_owned_event(
            event,
            owned,
            &mut state.generations,
            &mut state.processes,
            &mut state.logging,
            &mut state.retiring,
            state.signal_deadline,
        )? {
            events.push(event);
        }
    }
    state.retiring.prune();
    Ok(events)
}

/// Only an acknowledged foreground kill or ESRCH permits intentional disarm.
/// A retiring-set no-op is not delivery evidence: a previous kill may have
/// failed. Leave that guard fail-closed without sending another group request.
fn foreground_kill_allows_disarm_with<K>(already_retiring: bool, kill: K) -> bool
where
    K: FnOnce() -> io::Result<()>,
{
    if already_retiring {
        return false;
    }
    match kill() {
        Ok(()) => true,
        Err(error) => error.raw_os_error() == Some(libc::ESRCH),
    }
}

/// Translate one reaped event for a process this broker owns.
///
/// Returns the event to forward, or `None` when the state change carries no
/// ownership consequence. Reconciles generation bookkeeping and containment as
/// a side effect: a foreground exit disarms only after an acknowledged kill or
/// ESRCH, otherwise it closes the guard fail-closed. Tracked completion still
/// disarms intentionally. Every killed group stays retired until it drains.
fn correlate_owned_event(
    event: ChildEvent,
    owned: BrokerOwnedProcess,
    generations: &mut BTreeMap<Generation, BrokerGeneration>,
    processes: &mut BTreeMap<ProcessId, BrokerOwnedProcess>,
    logging: &mut BrokerLogging,
    retiring: &mut RetiringGroups,
    deadline: Option<Instant>,
) -> Result<Option<BrokerEvent>, ProcessBrokerError> {
    match owned {
        BrokerOwnedProcess::Generation(generation) => {
            if event.is_terminal()
                && let Some(entry) = generations.get(&generation)
            {
                let (group, armed, lifetime) = (entry.group, entry.guard.is_some(), entry.lifetime);
                let mut fail_closed = false;
                let remove_generation = if lifetime == LifetimeState::Foreground {
                    // Only the helper can safely deliver after the child reap:
                    // an unobserved helper death may already have lost the pin.
                    if let Some(guard) = entry.guard.as_ref() {
                        fail_closed =
                            !foreground_kill_allows_disarm_with(retiring.contains(group), || {
                                kill_and_retire(group, guard, retiring, deadline)
                            });
                    }
                    true
                } else {
                    if let Some(entry) = generations.get_mut(&generation) {
                        entry.child = None;
                    }
                    let completed =
                        matches!(lifetime, LifetimeState::Closed | LifetimeState::Failed);
                    if completed {
                        retire_completed_group(group, armed, retiring);
                    }
                    completed
                };
                if remove_generation {
                    if fail_closed {
                        fail_closed_generation_guard(generation, generations, processes)?;
                    } else {
                        disarm_generation_guard(generation, generations, processes)?;
                    }
                    generations.remove(&generation);
                    logging.child_reaped(generation);
                }
            }
            Ok(Some(BrokerEvent::Child { generation, event }))
        }
        // Only a guard that actually exited has stopped containing the group.
        // Waits also report job-control stops and resumes, and treating those
        // as containment failure would kill a healthy workload the moment its
        // guard was suspended. An exited guard no longer keeps its anchor
        // unreaped, so a descriptor group whose launcher is already gone has
        // no pin left and is awaited rather than killed.
        BrokerOwnedProcess::Guard(generation) if event.is_terminal() => {
            let target = generations.get_mut(&generation).map(|entry| {
                drop(entry.guard.take());
                (entry.group, entry.child)
            });
            if let Some((group, child)) = target {
                // Only an unreaped member leader (PID == PGID) can pin it now.
                // A nonleader can leave after a membership observation.
                let pin = GroupPin {
                    armed: false,
                    reused: pinned_by_another(generations, generation, group),
                };
                match child {
                    Some(child) => {
                        let _ =
                            kill_live_group(child.process(), group, pin, None, retiring, deadline);
                    }
                    None if !pin.reused => retiring.retire(group),
                    None => {}
                }
            }
            Ok(Some(BrokerEvent::ContainmentFailed { generation }))
        }
        BrokerOwnedProcess::Guard(_) | BrokerOwnedProcess::ReleasedGuard(_) => Ok(None),
    }
}

/// Drain the next reaped event, treating an empty subtree as sweep completion.
///
/// [`reap_any_event`] surfaces the operating system's `ECHILD` as an error so
/// probes can prove that no child was left behind. Inside the broker's own
/// drain that same signal only means every waitable child has been reaped, so
/// it folds to `Ok(None)`. This lets the loop keep draining until the subtree
/// is empty — routine once the broker holds the subreaper role and sweeps with
/// no owned processes — without collapsing the distinction the primitive keeps
/// for its callers.
fn next_reaped_event() -> Result<Option<ChildEvent>, ProcessBrokerError> {
    match reap_any_event() {
        Ok(event) => Ok(event),
        Err(error) if error.raw_os_error() == Some(libc::ECHILD) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Reap a child without an ownership record: a service left running on request,
/// which stays a child of the broker until that ends, or an adopted orphan.
///
/// # Errors
///
/// Returns an unowned-child error for any other child when the broker is not a
/// subreaper.
fn reap_unowned(
    process: ProcessId,
    event: ChildEvent,
    detached: &mut Option<ProcessId>,
    subreaper_active: bool,
) -> Result<(), ProcessBrokerError> {
    if *detached == Some(process) {
        if event.is_terminal() {
            *detached = None;
        }
        return Ok(());
    }
    reap_adopted_orphan(process, event, subreaper_active)
}

/// Account for a reaped process the broker never spawned.
///
/// Once the broker holds the child-subreaper role, orphaned grandchildren of
/// supervised services reparent to it and surface here as unowned reaps. The
/// wait already reaped the zombie, so containment only records the terminal
/// reap as a diagnostic; an adopted orphan is never a workload event and never
/// reaches restart policy. Without the subreaper role an unowned reap still
/// violates the broker's ownership invariant and stays a hard error.
///
/// # Errors
///
/// Returns an unowned-child error when the broker is not a subreaper, which
/// preserves the ownership check on platforms without the role.
fn reap_adopted_orphan(
    process: ProcessId,
    event: ChildEvent,
    subreaper_active: bool,
) -> Result<(), ProcessBrokerError> {
    if !subreaper_active {
        return Err(ProcessBrokerError(ProcessBrokerErrorKind::UnownedChild(
            process,
        )));
    }
    if event.is_terminal() {
        crate::diagnostic::report(format_args!(
            "immortal process broker: reaped adopted orphan {process}"
        ));
    }
    Ok(())
}

/// Release a generation's process-group guard and its ownership record.
///
/// Takes the guard, drops the broker's ownership of the guard process, and
/// disarms it under a bounded timeout so the guard exits without killing a
/// workload which finished normally. Absence is not an error: a generation
/// which never armed a guard, or whose guard was already disarmed, is a
/// no-op so shutdown and reap paths can both call this. A release that fails
/// without breaking ownership, such as a helper too slow to exit, is reported
/// as [`GuardRelease::Failed`] rather than as an error; see `guard_release`.
///
/// # Errors
///
/// Returns an error when the guard's process identity is unavailable, when
/// the ownership table disagrees about who owns the guard, when the
/// waitable-child policy was violated, or when the helper cannot be probed
/// after a failed release. An ownership disagreement means the broker's
/// containment invariant is already broken, so it is reported rather than
/// ignored.
pub(super) fn disarm_generation_guard(
    generation: Generation,
    generations: &mut BTreeMap<Generation, BrokerGeneration>,
    processes: &mut BTreeMap<ProcessId, BrokerOwnedProcess>,
) -> Result<GuardRelease, ProcessBrokerError> {
    let Some(guard) = take_generation_guard(generation, generations, processes)? else {
        return Ok(GuardRelease::Released);
    };
    let helper = guard.process()?;
    release_guard(generation, guard, helper, processes)
}

/// Close the owner after a failed/skipped foreground kill, preserving containment.
/// Disarming here would release the anchor while unsignalled members still live.
/// Drop resumes a stopped helper and gives EOF cleanup three seconds, then kills
/// the helper; its final reap still depends on kernel progress. The retired group
/// remains tracked. Identity/ownership mismatches fail as they do during disarm.
fn fail_closed_generation_guard(
    generation: Generation,
    generations: &mut BTreeMap<Generation, BrokerGeneration>,
    processes: &mut BTreeMap<ProcessId, BrokerOwnedProcess>,
) -> Result<(), ProcessBrokerError> {
    let Some(guard) = take_generation_guard(generation, generations, processes)? else {
        return Ok(());
    };
    let helper = guard.process()?;
    drop(guard);
    collect_closed_helper(generation, helper, processes)
}

/// Transfer the guard only after reconciling its process-ownership record.
/// Both intentional disarm and fail-closed Drop use this identical check;
/// absence is a no-op, while an inconsistent owner remains a broker error.
fn take_generation_guard(
    generation: Generation,
    generations: &mut BTreeMap<Generation, BrokerGeneration>,
    processes: &mut BTreeMap<ProcessId, BrokerOwnedProcess>,
) -> Result<Option<ProcessGroupGuard>, ProcessBrokerError> {
    let Some(guard) = generations
        .get_mut(&generation)
        .and_then(|entry| entry.guard.take())
    else {
        return Ok(None);
    };
    let process = guard.process()?;
    if processes.remove(&process) != Some(BrokerOwnedProcess::Guard(generation)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "process-group guard ownership is inconsistent",
        )
        .into());
    }
    Ok(Some(guard))
}

/// Await the group of a tracked generation that has just completed.
///
/// Completion means the launcher was reaped and every holder closed the
/// lifetime descriptor, so the generation is over and its group is never
/// signalled again. A member which closed the descriptor may still be running
/// or exiting, so the group is retired for shutdown to await; the guard is
/// disarmed right after, which releases its pin. A guard which already exited
/// killed and retired the group then; its ID may since have drained and been
/// reused, so it is not retired again.
pub(super) fn retire_completed_group(
    group: ProcessGroupId,
    guard_armed: bool,
    retiring: &mut RetiringGroups,
) {
    if guard_armed {
        retiring.retire(group);
    }
}

/// Report whether any supervised workload process is still owned.
///
/// Guard processes are deliberately excluded, so shutdown waits for real
/// workloads rather than for the containment guards which outlive them.
pub(super) fn has_workload_processes(processes: &BTreeMap<ProcessId, BrokerOwnedProcess>) -> bool {
    processes
        .values()
        .any(|owned| matches!(owned, BrokerOwnedProcess::Generation(_)))
}

#[cfg(test)]
mod tests;
