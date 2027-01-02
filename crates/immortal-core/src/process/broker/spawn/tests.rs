//! What a start records, what a failed one leaves, and how it is reported.

use std::{collections::BTreeMap, error::Error, io};

use super::{
    super::ProcessGroupId, BrokerEvent, BrokerGeneration, BrokerOwnedProcess, GuardedSpawnFailure,
    LifetimeState, ProcessId, RetiringGroups, SpawnError, SpawnFailure, SpawnStage,
    account_failed_spawn, refused_spawn, register_generation, unprepared_spawn,
};
use crate::supervisor::Generation;

fn generation() -> Result<Generation, Box<dyn Error>> {
    Generation::new(3).ok_or_else(|| "invalid test generation".into())
}

fn failure(cleanup_pending: Option<ProcessId>) -> GuardedSpawnFailure {
    GuardedSpawnFailure {
        error: SpawnError {
            stage: SpawnStage::Execute,
            failure: SpawnFailure::OperatingSystem,
            cleanup_pending,
            source: Some(io::Error::from_raw_os_error(libc::ENOENT)),
        },
        helper: None,
    }
}

/// A child left unreaped by a failed start must stay owned, or its reap would be
/// taken for an ownership violation, which ends the broker.
#[test]
fn a_failed_start_owns_the_child_it_left() -> Result<(), Box<dyn Error>> {
    let generation = generation()?;
    let child = ProcessId::new(4_242).ok_or("invalid test process")?;
    let mut processes = BTreeMap::new();

    let event = account_failed_spawn(generation, &failure(Some(child)), &mut processes)?;

    assert!(matches!(
        processes.get(&child),
        Some(BrokerOwnedProcess::Generation(owner)) if *owner == generation
    ));
    assert!(matches!(
        event,
        BrokerEvent::SpawnFailed {
            stage: SpawnStage::Execute,
            failure: SpawnFailure::OperatingSystem,
            os_error: Some(libc::ENOENT),
            cleanup_pending: Some(pending),
            ..
        } if pending == child
    ));
    Ok(())
}

#[test]
fn a_failed_start_without_a_child_owns_nothing() -> Result<(), Box<dyn Error>> {
    let mut processes = BTreeMap::new();
    let _event = account_failed_spawn(generation()?, &failure(None), &mut processes)?;
    assert!(processes.is_empty());
    Ok(())
}

/// The status names the stage, so a refusal must not look like a failed
/// descriptor, nor the other way round.
#[test]
fn a_start_that_never_forked_names_its_stage() -> Result<(), Box<dyn Error>> {
    assert!(matches!(
        refused_spawn(generation()?),
        BrokerEvent::SpawnFailed {
            stage: SpawnStage::Specification,
            failure: SpawnFailure::InvalidForkContract,
            os_error: None,
            cleanup_pending: None,
            ..
        }
    ));
    let exhausted = io::Error::from_raw_os_error(libc::EMFILE);
    assert!(matches!(
        unprepared_spawn(generation()?, &exhausted),
        BrokerEvent::SpawnFailed {
            stage: SpawnStage::DescriptorMapping,
            failure: SpawnFailure::OperatingSystem,
            os_error: Some(libc::EMFILE),
            cleanup_pending: None,
            ..
        }
    ));
    Ok(())
}

/// Registration itself releases a stale retiring entry for the new group's
/// ID, so no later failure can leave a kill path skipping the live group.
#[test]
fn registering_a_generation_releases_a_stale_retiring_entry() -> Result<(), Box<dyn Error>> {
    let generation = Generation::new(1).ok_or("invalid test generation")?;
    let reused = ProcessGroupId::try_from(4_242)?;
    let unrelated = ProcessGroupId::try_from(4_343)?;
    let mut generations = BTreeMap::new();
    let mut retiring = RetiringGroups::default();
    retiring.retire(reused);
    retiring.retire(unrelated);

    register_generation(
        &mut generations,
        &mut retiring,
        generation,
        BrokerGeneration {
            child: None,
            guard: None,
            group: reused,
            lifetime: LifetimeState::Foreground,
        },
    );
    assert!(generations.contains_key(&generation));
    assert!(!retiring.contains(reused));
    assert!(
        retiring.contains(unrelated),
        "only the reused ID is released"
    );
    Ok(())
}
