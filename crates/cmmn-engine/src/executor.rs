//! The task executor seam (M2d): how Process/Case/Decision tasks are
//! executed while the engine itself stays event-sourced and stateless.
//!
//! A [`TaskExecutor`] is a pluggable, application-owned adapter for one
//! composition kind ([`TaskCompositionKind::Process`], `Case`, or
//! `Decision`). It is registered per kind on a
//! [`crate::engine::CaseEngine`] via
//! [`with_task_executor`](crate::engine::CaseEngine::with_task_executor) and
//! invoked *inside* [`crate::engine::CaseEngine::apply`] exactly once, at the
//! moment a task instance of that kind becomes `Active` (`start` /
//! `manualStart`). The invocation's outcome is then recorded as ordinary
//! history events — case file transitions for output mappings, a plan item
//! completion or fault — so replay derives the same end state without ever
//! re-invoking the executor. The executor itself may hold state (it is a
//! service seam, not part of the replay model); the engine does not.

use std::fmt::Debug;

use cmmn_core::definition::TaskCompositionKind;
use cmmn_core::ids::{CaseId, PlanItemDefinitionId, PlanItemInstanceId};
use serde_json::Value;
use thiserror::Error;

/// One named input or output value crossing the case boundary.
///
/// The `parameter` names the value on the invoked side (the parameter of the
/// process/case/decision); the `value` is the transferred case file data. A
/// `None` value means the parameter carries JSON null.
#[derive(Debug, Clone, PartialEq)]
pub struct ParameterValue {
    /// The parameter name on the invoked side.
    pub parameter: String,
    /// The transferred value (JSON null when `Some(Value::Null)`).
    pub value: Option<Value>,
}

impl ParameterValue {
    /// Builds a value for `parameter` (JSON null is passed as `Some`).
    pub fn new(parameter: impl Into<String>, value: Value) -> Self {
        Self {
            parameter: parameter.into(),
            value: Some(value),
        }
    }
}

/// The invocation request handed to a [`TaskExecutor`] when a Process/Case/
/// Decision task instance becomes `Active`.
///
/// Inputs are the resolved input parameter mappings: the case file items
/// bound by the task definition, read at activation time (an optional FEEL
/// `transformation` applied first). The executor performs the invocation
/// synchronously and answers with a [`TaskResult`].
#[derive(Debug, Clone, PartialEq)]
pub struct TaskRequest {
    /// The running case invoking the task.
    pub case_id: CaseId,
    /// The task instance becoming active.
    pub instance_id: PlanItemInstanceId,
    /// The plan item definition of the task instance.
    pub definition_id: PlanItemDefinitionId,
    /// What is being invoked (`Process`, `Case`, or `Decision`).
    pub kind: TaskCompositionKind,
    /// The referenced process/case/decision (`processRef`/`caseRef`/
    /// `decisionRef`), if the definition carries one. How the reference
    /// resolves to an invocable element is the executor's concern.
    pub reference: Option<String>,
    /// Whether the task is blocking (Table 5.39 `isBlocking`): a blocking
    /// task waits for the invoked behavior; a non-blocking task fires and
    /// forgets.
    pub is_blocking: bool,
    /// The resolved input mappings (one entry per input mapping whose case
    /// file item carried a value).
    pub inputs: Vec<ParameterValue>,
}

/// The outcome of a [`TaskExecutor`] invocation.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskResult {
    /// Whether the invoked process/case/decision completed within this
    /// invocation. `true` makes the engine apply the output mappings and
    /// complete the task (Table 8.8 `complete`: "ProcessTask instances have
    /// launched a Process instance and, if output parameters are required,
    /// the Process instance has completed and returned the output
    /// parameters"). `false` leaves the instance `Active`: under the M2d
    /// synchronous-completion contract the invocation has been launched but
    /// not finished, and completing it later is the caller's concern (the
    /// engine does not poll; see DESIGN.md "Task composition (M2d)").
    pub completed: bool,
    /// The values produced by the invoked behavior, keyed by parameter name.
    /// Entries matching an output mapping of the task definition are written
    /// to the bound case file items; unrecognized entries are ignored.
    pub outputs: Vec<ParameterValue>,
}

/// Why a [`TaskExecutor`] invocation failed.
///
/// A failed invocation does **not** abort the case: the engine faults the
/// task instance (`Active` → `Failed`, Table 8.8 `fault` row — "exception or
/// software failure", which MUST NOT propagate), mirrors the spec's
/// fault-on-bad-reference requirement (§5.4.10.5–7: an unresolvable or
/// incompatible reference faults the task), and keeps the case running.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum TaskExecutionError {
    /// The invocation failed; the message is recorded on the task's
    /// `PlanItemFaulted` event trail for diagnostics.
    #[error("task execution failed: {0}")]
    Failed(String),
}

/// Executes Process/Case/Decision tasks on behalf of the engine (M2d).
///
/// Implementations are application-owned adapters over real service
/// endpoints — a BPMN engine for `Process`, a DMN evaluator for `Decision`
/// (e.g. dsntk), a child-case launcher for `Case`. They are invoked
/// synchronously inside [`crate::engine::CaseEngine::apply`]; see the module
/// docs for the exact contract.
pub trait TaskExecutor: Debug + Send + Sync {
    /// Executes the invoked process/case/decision for `request` and returns
    /// its outcome.
    ///
    /// Contract: `Ok(result)` with `completed = true` means the invocation
    /// finished and `result.outputs` carries its output values; `Ok(result)`
    /// with `completed = false` means the invocation was launched but has
    /// not finished (a blocking task instance stays `Active` — the caller
    /// supervises completion outside the engine). `Err` faults the task
    /// instance.
    fn execute(&self, request: &TaskRequest) -> Result<TaskResult, TaskExecutionError>;
}
