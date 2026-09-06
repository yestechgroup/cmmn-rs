//! Event-driven CMMN 1.1 case engine driving [`cmmn_core`] instances.
//!
//! [`CaseEngine`] owns a validated [`cmmn_core::definition::CaseDefinition`]
//! and offers `start` / `apply`: every [`CaseAction`] is translated into
//! guarded core transitions, after which a quiescence loop evaluates
//! sentries, activates stage children, and drives auto-completion, returning
//! all [`cmmn_core::event::CaseEvent`]s in order. Sentry satisfaction is
//! replayed from the case history, so the engine stays stateless with
//! respect to case instances.

pub mod action;
pub mod engine;
pub mod error;
pub mod executor;
mod run_state;
mod scope;
mod sentry;
#[cfg(feature = "sqlite")]
pub mod sqlite;
pub mod store;

pub use crate::action::CaseAction;
pub use crate::engine::{CaseEngine, PlanningOption};
pub use crate::error::EngineError;
pub use crate::executor::{
    ParameterValue, TaskExecutionError, TaskExecutor, TaskRequest, TaskResult,
};
#[cfg(feature = "sqlite")]
pub use crate::sqlite::SqliteCaseRepository;
pub use crate::store::{
    CaseEventSubscriber, CaseRepository, CaseService, CaseUpdate, RepoError, ServiceError,
};
