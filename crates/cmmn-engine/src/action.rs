//! Case-worker and system actions driving a running case.

use cmmn_core::ids::{CaseFileItemId, DiscretionaryItemId, PlanItemInstanceId};

/// An externally requested action on a case; the engine translates it into
/// guarded core transitions and then runs the sentry quiescence loop.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum CaseAction {
    /// `enable` on a plan item instance (`Available` → `Enabled`).
    Enable(PlanItemInstanceId),
    /// Make a plan item instance active: `start` from `Available`,
    /// `manualStart` from `Enabled`.
    Start(PlanItemInstanceId),
    /// `complete` on an active plan item instance.
    Complete(PlanItemInstanceId),
    /// `suspend` an active plan item instance.
    Suspend(PlanItemInstanceId),
    /// `resume` a suspended plan item instance.
    Resume(PlanItemInstanceId),
    /// Worker-driven `terminate` of an active plan item instance.
    Terminate(PlanItemInstanceId),
    /// `disable` an enabled plan item instance.
    Disable(PlanItemInstanceId),
    /// `reenable` a disabled plan item instance.
    ReEnable(PlanItemInstanceId),
    /// `fault` an active plan item instance (`Active` → `Failed`).
    Fault(PlanItemInstanceId),
    /// Plans a discretionary item into the context plan item instance
    /// (CMMN 1.1 §8.7). The context must be a `Stage` instance in `Active`
    /// state, or a `User` task instance in `Active` state (whose parent stage
    /// receives the planned instance). The planned occurrence is instantiated
    /// immediately (Table 8.13 active-context path) and follows the
    /// referenced definition's entry criteria and behavior rules.
    Plan {
        /// The discretionary item to plan.
        item: DiscretionaryItemId,
        /// The plan item instance (stage or user task) to plan into.
        context: PlanItemInstanceId,
    },
    /// `create` a case file item instance with content.
    CaseFileCreate(CaseFileItemId, Option<serde_json::Value>),
    /// `update` a case file item instance with content.
    CaseFileUpdate(CaseFileItemId, Option<serde_json::Value>),
    /// `delete` a case file item instance (terminal `Discarded`).
    CaseFileDelete(CaseFileItemId),
    /// `replace` a case file item instance's content.
    CaseFileReplace(CaseFileItemId, Option<serde_json::Value>),
    /// Raise the listened-for event on a `User` event listener instance
    /// (`occur`: `Available` → `Completed`).
    UserEvent(PlanItemInstanceId),
    /// A timer event listener's duration has elapsed (`occur`: `Available` →
    /// `Completed`).
    ///
    /// Timers are caller-driven: an external scheduler polls
    /// [`crate::CaseEngine::due_timers`] and injects this action once the
    /// deadline has passed. The engine validates the instance against its
    /// derived deadline and rejects premature fires.
    TimerFired(PlanItemInstanceId),
    /// Case-level `suspend`: `Active` → `Suspended`, cascading down.
    SuspendCase,
    /// Case-level `resume`: `Suspended` → `Active`, restoring children.
    ResumeCase,
    /// Case-level `terminate`: `Active` → `Terminated`, cascading down.
    TerminateCase,
    /// Case-level `complete`: `Active` → `Completed`; requires no open items.
    CompleteCase,
}
