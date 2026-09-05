//! Runtime states and the guarded transition vocabulary.
//!
//! The state machines follow OMG CMMN 1.1 (`formal/2016-06-01`):
//! Stage/Task per Table 8.8, EventListener/Milestone per Table 8.11, Case per
//! Table 8.6, and top-down propagation per Table 8.9. See `docs/spec-notes.md`.

use crate::definition::PlanItemTransition;

/// Plan item instance states — CMMN 1.1 §8.4, Table 8.4 (8 of the 9 shared
/// states). `Closed` is deliberately excluded: only the Case (outermost stage)
/// uses it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PlanItemState {
    /// Waiting for an entry criterion (sentry) to become TRUE.
    Available,
    /// Waiting for a case worker to start or disable the instance.
    Enabled,
    /// The instance is executing.
    Active,
    /// Work is temporarily paused by case worker or parent-stage decision.
    Suspended,
    /// Semi-terminal: disabled by case worker decision.
    Disabled,
    /// Semi-terminal: exception or software failure.
    Failed,
    /// Terminal (plan items): normal completion; for a milestone, "achieved".
    Completed,
    /// Terminal (plan items): termination by exit criterion or case worker.
    Terminated,
}

impl PlanItemState {
    /// Whether the state is terminal (`Completed`, `Terminated`).
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Terminated)
    }

    /// Whether the state is semi-terminal (`Disabled`, `Failed`).
    pub fn is_semi_terminal(self) -> bool {
        matches!(self, Self::Disabled | Self::Failed)
    }

    /// Whether the state counts as "done" for enclosing-stage completion
    /// (§8.4 after Table 8.4: terminal plus semi-terminal states).
    pub fn is_settled(self) -> bool {
        self.is_terminal() || self.is_semi_terminal()
    }
}

/// Case instance states — CMMN 1.1 §8.4.1, Table 8.5. `Completed` and `Failed`
/// are semi-terminal; `Terminated` and `Closed` are terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum CaseState {
    /// The case is executing.
    Active,
    /// Work on the case is temporarily paused.
    Suspended,
    /// Semi-terminal: all required plan items reached a done state.
    Completed,
    /// Semi-terminal: the outermost stage faulted.
    Failed,
    /// Terminal: termination by case worker or case-level exit criterion.
    Terminated,
    /// Terminal: administrative seal; the case file is read-only.
    Closed,
}

/// Case file item instance states — CMMN 1.1 §8.3, Table 8.1. The spec's Ø
/// ("not yet created", the source of `create`) is modeled as the absence of a
/// state, i.e. `Option<CaseFileItemState>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum CaseFileItemState {
    /// The item instance exists and carries content.
    Available,
    /// Terminal: the item was deleted.
    Discarded,
}

/// The guarded transitions a plan item instance can undergo.
///
/// Exactly the 17 values of the XSD `PlanItemTransition` (Table 5.31); these
/// are the engine-internal transition labels. `Create` is applied by the
/// constructors of [`crate::runtime::PlanItemInstance`] and `Close` is owned by
/// the case state machine, so neither is accepted by
/// [`crate::runtime::PlanItemInstance::transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PlanItemEvent {
    /// Case plan model only (owned by the case machine; rejected on plan items).
    Close,
    /// Stage/Task: `Active` → `Completed`.
    Complete,
    /// Handled by instance constructors; rejected by `transition`.
    Create,
    /// Stage/Task: `Enabled` → `Disabled`.
    Disable,
    /// Stage/Task: `Available` → `Enabled`.
    Enable,
    /// Stage/Task: `{Available, Enabled, Disabled, Active, Suspended, Failed}` → `Terminated`
    /// (Table 8.8 `exit`: exit criterion or parent-stage termination).
    Exit,
    /// Stage/Task: `Active` → `Failed`; never propagates (Table 8.9).
    Fault,
    /// Stage/Task: `Enabled` → `Active` (case worker decision).
    ManualStart,
    /// EventListener/Milestone: `Available` → `Completed`.
    Occur,
    /// Stage/Task: `Suspended` → the state held before suspension (Table 8.9 note 2).
    ParentResume,
    /// Stage/Task: `{Available, Enabled, Disabled, Active}` → `Suspended`.
    ParentSuspend,
    /// Stage/Task/case plan model: `Failed` → `Active` (never for
    /// EventListener/Milestone, which cannot fail).
    Reactivate,
    /// Stage/Task: `Disabled` → `Enabled`.
    Reenable,
    /// Stage/Task: `Suspended` → `Active`; EventListener/Milestone: `Suspended` → `Available`.
    Resume,
    /// Stage/Task: `Available` → `Active` (entry criterion without manual activation).
    Start,
    /// Stage/Task: `Active` → `Suspended`; EventListener/Milestone: `Available` → `Suspended`.
    Suspend,
    /// Stage/Task: `Active` → `Terminated`; EventListener/Milestone:
    /// `{Available, Suspended}` → `Terminated` (Table 8.11 `terminate` and
    /// `parent terminate` rows share this input event).
    Terminate,
}

impl PlanItemEvent {
    /// The observable standard event (Table 5.31) emitted for this transition.
    /// The mapping is 1:1; sentries match on these values.
    pub fn observable(self) -> PlanItemTransition {
        match self {
            Self::Close => PlanItemTransition::Close,
            Self::Complete => PlanItemTransition::Complete,
            Self::Create => PlanItemTransition::Create,
            Self::Disable => PlanItemTransition::Disable,
            Self::Enable => PlanItemTransition::Enable,
            Self::Exit => PlanItemTransition::Exit,
            Self::Fault => PlanItemTransition::Fault,
            Self::ManualStart => PlanItemTransition::ManualStart,
            Self::Occur => PlanItemTransition::Occur,
            Self::ParentResume => PlanItemTransition::ParentResume,
            Self::ParentSuspend => PlanItemTransition::ParentSuspend,
            Self::Reactivate => PlanItemTransition::Reactivate,
            Self::Reenable => PlanItemTransition::Reenable,
            Self::Resume => PlanItemTransition::Resume,
            Self::Start => PlanItemTransition::Start,
            Self::Suspend => PlanItemTransition::Suspend,
            Self::Terminate => PlanItemTransition::Terminate,
        }
    }
}

/// The case-level guarded transitions — CMMN 1.1 §8.4.1, Table 8.6
/// (`create` is applied by [`crate::runtime::CaseInstance::start`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum CaseTransition {
    /// `Active` → `Suspended`; propagates down to all plan items.
    Suspend,
    /// `Suspended` → `Active`; children return to their pre-suspend states.
    Resume,
    /// `Active` → `Terminated`; propagates down (children `exit`/`terminate`).
    Terminate,
    /// `Active` → `Completed`; requires no open plan items (§8.4.1).
    Complete,
    /// `Active` → `Failed` (outermost stage faulted); never propagates.
    Fault,
    /// `{Completed, Terminated, Failed, Suspended}` → `Active`.
    Reactivate,
    /// `{Completed, Terminated, Failed, Suspended}` → `Closed` (terminal).
    Close,
}

/// The lifecycle class of a plan item, selecting its transition table:
/// Stage/Task share Table 8.8, EventListener/Milestone share Table 8.11.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PlanItemKindClass {
    /// Stage and Task instances (Table 8.8).
    StageTask,
    /// EventListener and Milestone instances (Table 8.11).
    MilestoneListener,
}

type Rule = (PlanItemEvent, &'static [PlanItemState], PlanItemState);

/// Stage/Task transition rules — CMMN 1.1 Table 8.8. The dynamic `parentResume`
/// row (target = pre-suspend state, note 2 of Table 8.9) is handled in code.
const STAGE_TASK_RULES: &[Rule] = &[
    (
        PlanItemEvent::Enable,
        &[PlanItemState::Available],
        PlanItemState::Enabled,
    ),
    (
        PlanItemEvent::Start,
        &[PlanItemState::Available],
        PlanItemState::Active,
    ),
    (
        PlanItemEvent::ManualStart,
        &[PlanItemState::Enabled],
        PlanItemState::Active,
    ),
    (
        PlanItemEvent::Disable,
        &[PlanItemState::Enabled],
        PlanItemState::Disabled,
    ),
    (
        PlanItemEvent::Reenable,
        &[PlanItemState::Disabled],
        PlanItemState::Enabled,
    ),
    (
        PlanItemEvent::Suspend,
        &[PlanItemState::Active],
        PlanItemState::Suspended,
    ),
    (
        PlanItemEvent::Resume,
        &[PlanItemState::Suspended],
        PlanItemState::Active,
    ),
    (
        PlanItemEvent::Complete,
        &[PlanItemState::Active],
        PlanItemState::Completed,
    ),
    (
        PlanItemEvent::Terminate,
        &[PlanItemState::Active],
        PlanItemState::Terminated,
    ),
    (
        PlanItemEvent::Exit,
        &[
            PlanItemState::Available,
            PlanItemState::Enabled,
            PlanItemState::Disabled,
            PlanItemState::Active,
            PlanItemState::Suspended,
            PlanItemState::Failed,
        ],
        PlanItemState::Terminated,
    ),
    (
        PlanItemEvent::Fault,
        &[PlanItemState::Active],
        PlanItemState::Failed,
    ),
    (
        PlanItemEvent::Reactivate,
        &[PlanItemState::Failed],
        PlanItemState::Active,
    ),
    (
        PlanItemEvent::ParentSuspend,
        &[
            PlanItemState::Available,
            PlanItemState::Enabled,
            PlanItemState::Disabled,
            PlanItemState::Active,
        ],
        PlanItemState::Suspended,
    ),
];

/// EventListener/Milestone transition rules — CMMN 1.1 Table 8.11. The
/// `terminate` row merges the spec's `terminate` (`Available`) and
/// `parent terminate` (`{Available, Suspended}`) rows, which share the same
/// input event. `parentResume` is handled in code like for Stage/Task; note
/// that Table 8.9 propagates suspension into these items as plain `suspend`,
/// so they have no `parentSuspend` row.
const MILESTONE_LISTENER_RULES: &[Rule] = &[
    (
        PlanItemEvent::Occur,
        &[PlanItemState::Available],
        PlanItemState::Completed,
    ),
    (
        PlanItemEvent::Suspend,
        &[PlanItemState::Available],
        PlanItemState::Suspended,
    ),
    (
        PlanItemEvent::Resume,
        &[PlanItemState::Suspended],
        PlanItemState::Available,
    ),
    (
        PlanItemEvent::Terminate,
        &[PlanItemState::Available, PlanItemState::Suspended],
        PlanItemState::Terminated,
    ),
];

impl PlanItemKindClass {
    /// Looks up the transition rule for `event` in this class's spec table:
    /// the legal source states and the target state.
    pub(crate) fn rule(
        self,
        event: PlanItemEvent,
    ) -> Option<(&'static [PlanItemState], PlanItemState)> {
        let table = match self {
            Self::StageTask => STAGE_TASK_RULES,
            Self::MilestoneListener => MILESTONE_LISTENER_RULES,
        };
        table
            .iter()
            .find(|(candidate, _, _)| *candidate == event)
            .map(|(_, from, to)| (*from, *to))
    }

    /// The event a child instance receives when its parent stage undergoes
    /// `parent_event` — CMMN 1.1 Table 8.9 (top-down propagation). `None`
    /// means the parent transition does not propagate (e.g. `fault`, which
    /// MUST NOT propagate, and `complete`, whose rows leave all children
    /// unchanged). Child suspension propagates as `parentSuspend` to
    /// Stage/Task children and as `suspend` to EventListener/Milestone
    /// children; a parent leaving `Suspended` propagates `parentResume` /
    /// `resume`; a parent reaching `Terminated` propagates `exit` /
    /// `terminate`.
    pub(crate) fn cascade_event(self, parent_event: PlanItemEvent) -> Option<PlanItemEvent> {
        match (self, parent_event) {
            (Self::StageTask, PlanItemEvent::Suspend | PlanItemEvent::ParentSuspend) => {
                Some(PlanItemEvent::ParentSuspend)
            }
            (Self::MilestoneListener, PlanItemEvent::Suspend | PlanItemEvent::ParentSuspend) => {
                Some(PlanItemEvent::Suspend)
            }
            (Self::StageTask, PlanItemEvent::Resume | PlanItemEvent::ParentResume) => {
                Some(PlanItemEvent::ParentResume)
            }
            (Self::MilestoneListener, PlanItemEvent::Resume | PlanItemEvent::ParentResume) => {
                Some(PlanItemEvent::Resume)
            }
            (Self::StageTask, PlanItemEvent::Terminate | PlanItemEvent::Exit) => {
                Some(PlanItemEvent::Exit)
            }
            (Self::MilestoneListener, PlanItemEvent::Terminate | PlanItemEvent::Exit) => {
                Some(PlanItemEvent::Terminate)
            }
            _ => None,
        }
    }
}
