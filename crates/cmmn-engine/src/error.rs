//! Engine-level errors.

use chrono::{DateTime, Utc};
use cmmn_core::definition::DefinitionError;
use cmmn_core::definition::TaskCompositionKind;
use cmmn_core::duration::DurationError;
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
    /// A caller-driven timer action was rejected.
    #[error(transparent)]
    Timer(#[from] TimerError),
    /// A user event was raised on an instance that is not a `User` event
    /// listener (Table 8.11 `occur`: only User event listeners consume
    /// raised user events; timers elapse via `TimerFired`).
    #[error(
        "user events can only be raised on `User` event listener instances, but `{instance_id}` is not one"
    )]
    UserEventOnNonUserListener {
        /// The targeted plan item instance.
        instance_id: String,
    },
    /// A timer event listener carries an ISO-8601 duration that could not be
    /// parsed (engine construction; like FEEL, bad timer expressions fail
    /// fast).
    #[error("timer event listener `{plan_item_id}` has an invalid ISO-8601 duration: {error}")]
    TimerDuration {
        /// The timer event listener plan item.
        plan_item_id: String,
        /// Why the duration string is invalid.
        error: DurationError,
    },
    /// Discretionary planning failed.
    #[error(transparent)]
    Planning(#[from] PlanningError),
    /// A Process/Case/Decision task instance became `Active` but no
    /// [`crate::TaskExecutor`] is registered for its kind (M2d). The task
    /// stays `Active`; the caller must register an executor for the kind and
    /// re-drive the case from before the activation.
    #[error(
        "no task executor is registered for {kind:?} tasks, so instance `{instance_id}` cannot execute"
    )]
    UnsupportedTask {
        /// The composition kind without an executor.
        kind: TaskCompositionKind,
        /// The task instance that cannot execute.
        instance_id: String,
    },
    /// A parameter mapping of a Process/Case/Decision task could not be
    /// applied (M2d).
    #[error(transparent)]
    TaskMapping(#[from] TaskMappingError),
}

/// A failure while applying the parameter mappings of a composition task
/// (M2d).
#[derive(Debug, Clone, PartialEq, Error)]
pub enum TaskMappingError {
    /// An input mapping's bound case file item is not in the `Available`
    /// state (not created yet, or discarded), so no value can be read.
    #[error(
        "input mapping `{parameter}` of task instance `{instance_id}` reads case file item `{case_file_item_id}` which is not available"
    )]
    InputUnavailable {
        /// The mapping's parameter name.
        parameter: String,
        /// The task instance being executed.
        instance_id: String,
        /// The bound case file item definition.
        case_file_item_id: String,
    },
}

/// A failure of a caller-driven timer action or deadline query.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum TimerError {
    /// The action targeted a plan item instance that is not a timer event
    /// listener.
    #[error("instance `{instance_id}` is not a timer event listener")]
    NotTimerListener {
        /// The targeted plan item instance.
        instance_id: String,
    },
    /// The instance is not currently listening (not `Available`, or an
    /// ancestor stage is not `Active`).
    #[error("timer `{instance_id}` is not armed: {reason}")]
    NotArmed {
        /// The timer event listener instance.
        instance_id: String,
        /// Why the instance is not listening right now.
        reason: String,
    },
    /// The timer's duration has not yet elapsed: the fire was injected too
    /// early.
    #[error("timer `{instance_id}` is not due: its deadline `{deadline}` is after `{at}`")]
    NotDue {
        /// The timer event listener instance.
        instance_id: String,
        /// The instant the timer elapses.
        deadline: DateTime<Utc>,
        /// The instant the premature fire was injected.
        at: DateTime<Utc>,
    },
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
