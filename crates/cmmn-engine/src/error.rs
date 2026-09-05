//! Engine-level errors.

use cmmn_core::definition::DefinitionError;
use cmmn_core::expression::ExpressionError;
use cmmn_core::runtime::{CaseState, TransitionError};
use thiserror::Error;

/// A failure raised by [`crate::CaseEngine`] operations.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum EngineError {
    /// The case definition failed structural validation.
    #[error(transparent)]
    Definition(#[from] DefinitionError),
    /// A sentry if-part could not be parsed or evaluated.
    #[error(transparent)]
    Expression(#[from] ExpressionError),
    /// A guarded core transition rejected the requested event.
    #[error(transparent)]
    Transition(#[from] TransitionError),
    /// The action requires an active case (plan item work and the
    /// suspend/terminate/complete case transitions).
    #[error("case is not active (current state: `{0:?}`)")]
    CaseNotActive(CaseState),
    /// The quiescence loop exceeded its safety iteration cap.
    #[error("sentry evaluation did not quiesce after {0} loop iterations")]
    DidNotQuiesce(usize),
    /// The case instance was not started from this engine's definition.
    #[error("case instance `{case}` does not instantiate case definition `{engine}`")]
    DefinitionMismatch {
        /// The definition the case instance was started from.
        case: String,
        /// The definition the engine was built with.
        engine: String,
    },
    /// Discretionary planning failed.
    #[error(transparent)]
    Planning(#[from] PlanningError),
}

/// A failure raised while planning a discretionary item (CMMN 1.1 §8.7).
#[derive(Debug, Clone, PartialEq, Error)]
pub enum PlanningError {
    /// The discretionary item does not exist in the case definition.
    #[error("unknown discretionary item `{item_id}`")]
    UnknownDiscretionaryItem {
        /// The missing discretionary item.
        item_id: String,
    },
    /// The context instance does not exist in the running case.
    #[error("planning context instance `{context_id}` does not exist")]
    UnknownContext {
        /// The missing context instance.
        context_id: String,
    },
    /// The context instance has no planning table for its definition.
    #[error("planning context `{context_id}` has no planning table")]
    ContextWithoutTable {
        /// The plan item definition of the context instance.
        context_id: String,
    },
    /// The discretionary item is not offered by the context's planning table.
    #[error("discretionary item `{item_id}` is not offered by planning table `{table_id}`")]
    ItemNotOffered {
        /// The discretionary item.
        item_id: String,
        /// The planning table the item was expected in.
        table_id: String,
    },
    /// The item's applicability rules evaluate to FALSE on the current case
    /// file (Table 5.38), so planning is not allowed right now.
    #[error("discretionary item `{item_id}` is not applicable for planning right now")]
    ItemNotApplicable {
        /// The discretionary item.
        item_id: String,
    },
    /// The referenced Task definition does not exist.
    #[error("discretionary item `{item_id}` references unknown definition `{definition_id}`")]
    UnknownDefinition {
        /// The discretionary item.
        item_id: String,
        /// The missing definition.
        definition_id: String,
    },
    /// The referenced definition is not a plan-able Task.
    #[error("discretionary item `{item_id}` references non-plan-able definition `{definition_id}`")]
    DefinitionNotPlanAble {
        /// The discretionary item.
        item_id: String,
        /// The referenced definition.
        definition_id: String,
    },
    /// The context instance must be `Active` for planning (Table 8.13; M2b
    /// engine scope: planning into non-active contexts, whose instances would
    /// only be created when the context becomes active, is deferred).
    #[error("planning requires an `Active` context instance, got state for `{context_id}`")]
    ContextNotActive {
        /// The definition of the context instance.
        context_id: String,
    },
    /// The human-task planning context has no parent stage instance.
    #[error("human task planning context `{context_id}` has no parent stage instance")]
    ContextWithoutParent {
        /// The definition of the context instance.
        context_id: String,
    },
}
