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
}
