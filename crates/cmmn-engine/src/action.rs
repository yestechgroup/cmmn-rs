//! Case-worker and system actions driving a running case.

use cmmn_core::ids::{CaseFileItemId, PlanItemInstanceId};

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
    /// Case-level `suspend`: `Active` → `Suspended`, cascading down.
    SuspendCase,
    /// Case-level `resume`: `Suspended` → `Active`, restoring children.
    ResumeCase,
    /// Case-level `terminate`: `Active` → `Terminated`, cascading down.
    TerminateCase,
    /// Case-level `complete`: `Active` → `Completed`; requires no open items.
    CompleteCase,
}
