use std::error::Error;
use std::io;

use super::super::group_signal::kill_and_retire_with;
use super::super::logging::BrokerLoggingPlan;
use super::super::state::BrokerOwnedProcess;
use super::{
    BTreeMap, BrokerEvent, BrokerLogging, ChildEvent, ProcessGroupId, ProcessId, RetiringGroups,
    correlate_owned_event, retire_completed_group,
};
use crate::supervisor::Generation;

/// Only delivery success or ESRCH permits releasing containment intentionally.
/// Every other outcome keeps the group retired and selects owner-loss cleanup.
#[test]
fn foreground_guard_disarms_only_after_delivery_or_esrch() -> Result<(), Box<dyn Error>> {
    let group = ProcessGroupId::try_from(GUARD_PID)?;
    for (delivery, expected, retired) in [
        (Ok(()), true, true),
        (Err(io::Error::from_raw_os_error(libc::ESRCH)), true, false),
        (Err(io::Error::from(io::ErrorKind::TimedOut)), false, true),
        (Err(io::Error::from(io::ErrorKind::BrokenPipe)), false, true),
        (Err(io::Error::from_raw_os_error(libc::EPERM)), false, true),
        (Err(io::Error::from_raw_os_error(libc::EIO)), false, true),
    ] {
        let mut retiring = RetiringGroups::default();
        let disarm = super::foreground_kill_allows_disarm_with(false, || {
            kill_and_retire_with(group, &mut retiring, |_| delivery)
        });
        assert_eq!(disarm, expected);
        assert_eq!(retiring.contains(group), retired);
    }
    Ok(())
}

/// A previous failed kill can have retired the group. The no-op success from
/// kill-and-retire is not an acknowledgment and cannot authorize disarm.
#[test]
fn foreground_retired_group_keeps_fail_closed_cleanup_without_resignalling()
-> Result<(), Box<dyn Error>> {
    let group = ProcessGroupId::try_from(GUARD_PID)?;
    let mut retiring = RetiringGroups::default();
    let failed = kill_and_retire_with(group, &mut retiring, |_| {
        Err(io::Error::from(io::ErrorKind::TimedOut))
    });
    assert!(failed.is_err());
    let mut attempted = false;
    let disarm = super::foreground_kill_allows_disarm_with(retiring.contains(group), || {
        attempted = true;
        kill_and_retire_with(group, &mut retiring, |_| Ok(()))
    });
    assert!(!disarm && !attempted);
    assert!(retiring.contains(group));
    Ok(())
}

const GUARD_PID: i32 = 4_242;

/// A completed tracked group is awaited without a signal, unless its guard
/// already exited and retired it, since its ID may have been reused since.
#[test]
fn a_completed_tracked_group_is_retired_only_while_its_guard_is_armed() -> Result<(), Box<dyn Error>>
{
    let group = ProcessGroupId::try_from(GUARD_PID)?;
    let mut retiring = RetiringGroups::default();
    retire_completed_group(group, false, &mut retiring);
    assert!(
        !retiring.contains(group),
        "a disarmed group was retired again"
    );
    retire_completed_group(group, true, &mut retiring);
    assert!(retiring.contains(group));
    Ok(())
}

fn guard_process() -> Result<ProcessId, Box<dyn Error>> {
    ProcessId::new(GUARD_PID).ok_or_else(|| "invalid test process id".into())
}

fn test_generation() -> Result<Generation, Box<dyn Error>> {
    Generation::new(1).ok_or_else(|| "invalid test generation".into())
}

fn empty_logging() -> Result<BrokerLogging, Box<dyn Error>> {
    Ok(BrokerLogging::prepare(BrokerLoggingPlan {
        local_files: Vec::new(),
        logger: None,
    })?)
}

/// Regression: a suspended guard is not a containment failure.
///
/// Waits report job-control stops and resumes alongside exits. The guard
/// arm acted on every event, so delivering `SIGSTOP` to the guard killed
/// the workload group and reported containment failure, which the executor
/// escalates into a supervisor abort.
#[test]
fn a_stopped_guard_is_not_a_containment_failure() -> Result<(), Box<dyn Error>> {
    let generation = test_generation()?;
    let process = guard_process()?;
    let mut generations = BTreeMap::new();
    let mut processes = BTreeMap::from([(process, BrokerOwnedProcess::Guard(generation))]);
    let mut logging = empty_logging()?;

    for event in [
        ChildEvent::Stopped {
            pid: process,
            signal: 19,
        },
        ChildEvent::Continued { pid: process },
    ] {
        let forwarded = correlate_owned_event(
            event,
            BrokerOwnedProcess::Guard(generation),
            &mut generations,
            &mut processes,
            &mut logging,
            &mut RetiringGroups::default(),
            None,
        )?;
        assert!(forwarded.is_none(), "{event:?} must forward no event");
    }

    // A stopped guard remains owned and waitable, so its ownership entry
    // must survive for the eventual terminal event to correlate against.
    assert_eq!(
        processes.get(&process).copied(),
        Some(BrokerOwnedProcess::Guard(generation))
    );
    Ok(())
}

/// A guard that exits still fails containment closed.
#[test]
fn an_exited_guard_reports_containment_failure() -> Result<(), Box<dyn Error>> {
    let generation = test_generation()?;
    let process = guard_process()?;
    let mut generations = BTreeMap::new();
    let mut processes = BTreeMap::new();
    let mut logging = empty_logging()?;

    let forwarded = correlate_owned_event(
        ChildEvent::Exited {
            pid: process,
            code: 0,
        },
        BrokerOwnedProcess::Guard(generation),
        &mut generations,
        &mut processes,
        &mut logging,
        &mut RetiringGroups::default(),
        None,
    )?;
    assert_eq!(
        forwarded,
        Some(BrokerEvent::ContainmentFailed { generation })
    );
    Ok(())
}

/// A signalled guard is terminal too, and must not be mistaken for a stop.
#[test]
fn a_signalled_guard_reports_containment_failure() -> Result<(), Box<dyn Error>> {
    let generation = test_generation()?;
    let process = guard_process()?;
    let mut generations = BTreeMap::new();
    let mut processes = BTreeMap::new();
    let mut logging = empty_logging()?;

    let forwarded = correlate_owned_event(
        ChildEvent::Signaled {
            pid: process,
            signal: 9,
        },
        BrokerOwnedProcess::Guard(generation),
        &mut generations,
        &mut processes,
        &mut logging,
        &mut RetiringGroups::default(),
        None,
    )?;
    assert_eq!(
        forwarded,
        Some(BrokerEvent::ContainmentFailed { generation })
    );
    Ok(())
}

/// Regression: without the subreaper role, the end of a service that `exit` had
/// left running was an unowned child, which ended the broker with a failure.
#[test]
fn the_end_of_a_detached_service_is_no_fault() -> Result<(), Box<dyn Error>> {
    let (service, other) = (ProcessId::try_from(4242)?, ProcessId::try_from(4243)?);
    let mut detached = Some(service);
    let stopped = ChildEvent::Stopped {
        pid: service,
        signal: 19,
    };
    let exited = ChildEvent::Exited {
        pid: service,
        code: 0,
    };
    super::reap_unowned(service, stopped, &mut detached, false)?;
    let stranger = ChildEvent::Exited {
        pid: other,
        code: 0,
    };
    assert!(super::reap_unowned(other, stranger, &mut detached, false).is_err());
    super::reap_unowned(service, exited, &mut detached, false)?;
    assert_eq!(detached, None);
    // Its ID may belong to another process from now on.
    assert!(super::reap_unowned(service, exited, &mut detached, false).is_err());
    Ok(())
}
