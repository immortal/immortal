//! Local-file routing, shared external-logger planning, and file rotation.
//!
//! Configuration normalizes into strict local routes plus at most one external
//! sink. Combined routes use one file adapter; selected routes keep stdout and
//! stderr independent locally while both may converge on the shared sink.
//! This facade preserves `immortal_core::logging` as the single public path
//! while private children own the cohesive pieces: `plan` describes the desired
//! graph, `error` owns typed failures, and `rotation` owns the rotating file
//! adapter and archive catalog. The executor runs the planned loggers and orders
//! their shutdown; the process broker owns their pipes.

mod error;
mod plan;
mod rotation;

pub use self::error::LoggingError;
pub use self::plan::{FileRoutePlan, LoggerStage, LoggingPlan, OutputStream};
pub(crate) use self::rotation::resolve_link;
pub use self::rotation::{Archive, MAX_ROTATED_NAME_BYTES, RotatingFile, RotationPolicy, archives};

#[cfg(test)]
mod tests;
