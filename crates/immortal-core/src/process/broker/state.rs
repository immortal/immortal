//! Broker-owned lifecycle state shared across the event loop, dispatch, spawn,
//! and reap boundaries.
//!
//! Every type here is a plain data holder destructured or mutated by its
//! sibling modules rather than exposing its own behavior: [`BrokerGeneration`]
//! and [`BrokerOwnedProcess`] track which processes the broker must reap and
//! why, [`RetiringGroups`] tracks killed groups which must drain before the
//! broker exits, [`BrokerRuntimeState`] is the single event-loop-owned aggregate, and
//! its optional phase deadline bounds helper signalling even during reap drains,
//! and [`ReadinessObservation`]/[`LifetimeObservation`] carry results back from
//! detached readiness/lifetime-wait tasks through their bounded channels.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use crate::readiness::ReadinessError;
use crate::supervisor::Generation;

use super::logging::BrokerLogging;
use super::retiring::RetiringGroups;
use super::types::BrokerLifetimePlan;
use super::{ProcessGroupGuard, ProcessGroupId, ProcessId, SpawnedProcess};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LifetimeState {
    Foreground,
    Tracking,
    Closed,
    Failed,
}

pub(super) struct BrokerGeneration {
    pub(super) child: Option<SpawnedProcess>,
    pub(super) guard: Option<ProcessGroupGuard>,
    pub(super) group: ProcessGroupId,
    pub(super) lifetime: LifetimeState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum BrokerOwnedProcess {
    Generation(Generation),
    Guard(Generation),
    /// A guard helper whose release failed while it was still exiting. It no
    /// longer pins anything; its eventual reap is only collected.
    ReleasedGuard(Generation),
}

pub(super) struct BrokerRuntimeState {
    pub(super) generations: BTreeMap<Generation, BrokerGeneration>,
    pub(super) logging: BrokerLogging,
    pub(super) lifetime_cleanup: Option<BrokerLifetimePlan>,
    pub(super) lifetime_sender: mpsc::Sender<LifetimeObservation>,
    pub(super) processes: BTreeMap<ProcessId, BrokerOwnedProcess>,
    pub(super) readiness_sender: mpsc::Sender<ReadinessObservation>,
    /// Generations whose readiness outcome has not been observed yet.
    pub(super) awaiting_readiness: BTreeSet<Generation>,
    /// A service left running on request, which stays a child of the broker.
    pub(super) detached: Option<ProcessId>,
    /// Groups the broker killed or released which must drain before it may exit.
    pub(super) retiring: RetiringGroups,
    /// Active ordered-shutdown/supervisor-loss phase deadline, shared by signal
    /// sweeps and foreground-reap kills. None outside those phases.
    pub(super) signal_deadline: Option<Instant>,
    /// Whether this broker holds the child-subreaper role and therefore reaps
    /// adopted orphans instead of treating an unowned reap as a fatal error.
    pub(super) subreaper_active: bool,
}

/// How long a reap is held back for a readiness token already written.
pub(super) const READINESS_SETTLE: Duration = Duration::from_millis(50);

pub(super) struct ReadinessObservation {
    pub(super) generation: Generation,
    pub(super) result: Result<(), ReadinessError>,
}

pub(super) struct LifetimeObservation {
    pub(super) generation: Generation,
    pub(super) result: io::Result<()>,
}

pub(super) struct BrokerSpawnState<'a> {
    pub(super) generations: &'a mut BTreeMap<Generation, BrokerGeneration>,
    pub(super) lifetime_sender: &'a mpsc::Sender<LifetimeObservation>,
    pub(super) processes: &'a mut BTreeMap<ProcessId, BrokerOwnedProcess>,
    pub(super) readiness_sender: &'a mpsc::Sender<ReadinessObservation>,
    pub(super) awaiting_readiness: &'a mut BTreeSet<Generation>,
    pub(super) logging: &'a BrokerLogging,
    pub(super) retiring: &'a mut RetiringGroups,
}
