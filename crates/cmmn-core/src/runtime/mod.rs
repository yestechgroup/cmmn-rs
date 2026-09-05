//! Runtime instances ("what is happening") and their guarded state machines.
//!
//! Definition/instance split per DESIGN.md: a [`CaseInstance`] instantiates a
//! [`crate::definition::CaseDefinition`]. All mutation flows through guarded
//! transitions that validate against the CMMN 1.1 lifecycle tables
//! (§8.4, Tables 8.6/8.8/8.11) and propagate per Table 8.9, appending
//! [`crate::event::CaseEventRecord`]s to the case history.

mod case;
mod case_file;
mod plan_item;
mod state;

pub use crate::runtime::case::CaseInstance;
pub use crate::runtime::case_file::{CaseFile, CaseFileItemInstance};
pub use crate::runtime::plan_item::PlanItemInstance;
pub use crate::runtime::state::{
    CaseFileItemState, CaseState, CaseTransition, PlanItemEvent, PlanItemKindClass, PlanItemState,
};

use thiserror::Error;

/// A rejected guarded transition.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum TransitionError {
    /// The event is not legal in the instance's current state.
    #[error("invalid transition `{event}` from state `{state}`")]
    InvalidTransition {
        /// The current state name.
        state: String,
        /// The rejected event name.
        event: String,
    },
    /// No instance exists under the given identifier.
    #[error("unknown instance `{id}`")]
    UnknownInstance {
        /// The unknown identifier.
        id: String,
    },
    /// An engine-derived event was recorded into a case it does not belong
    /// to (a programming error in the caller of
    /// [`CaseInstance::record_engine_event`](crate::runtime::CaseInstance::record_engine_event);
    /// events carry their own case id and the history of a case must only
    /// ever hold its own events).
    #[error("cannot record an event of case `{event_case}` into case `{case}`")]
    EventCaseMismatch {
        /// The case the event belongs to.
        event_case: String,
        /// The case it was recorded into.
        case: String,
    },
    /// The operation requires an active case (e.g. dispatching to plan items
    /// of a suspended case, or writing to the case file of a closed case).
    #[error("case is not active (current state: `{current}`)")]
    CaseNotActive {
        /// The current case state name.
        current: String,
    },
    /// Case completion was requested while open plan items remain.
    #[error("case cannot complete, open items: {}", blocking.join(", "))]
    CaseNotCompletable {
        /// Identifiers of the blocking plan item instances.
        blocking: Vec<String>,
    },
    /// A `create` transition was applied to an existing case file item instance.
    #[error("case file item `{item}` already created")]
    CaseFileAlreadyCreated {
        /// The case file item definition identifier.
        item: String,
    },
    /// A content transition was applied to a case file item still in Ø.
    #[error("case file item `{item}` not created yet")]
    CaseFileNotCreated {
        /// The case file item definition identifier.
        item: String,
    },
    /// A transition was applied to a discarded case file item (terminal).
    #[error("case file item `{item}` is discarded")]
    CaseFileDiscarded {
        /// The case file item definition identifier.
        item: String,
    },
    /// The transition requires content but none was provided.
    #[error("transition `{transition}` requires a value")]
    MissingValue {
        /// The transition name.
        transition: String,
    },
    /// A child/reference transition was applied to non-array content.
    #[error("case file item `{item}` content is not an array")]
    CaseFileValueNotArray {
        /// The case file item definition identifier.
        item: String,
    },
    /// The element to remove was not found in the array content.
    #[error("element not found in case file item `{item}`")]
    CaseFileElementNotFound {
        /// The case file item definition identifier.
        item: String,
    },
}
