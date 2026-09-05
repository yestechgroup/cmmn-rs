//! A runtime instance of a plan item, with its guarded state machine.

use chrono::{DateTime, Utc};

use crate::definition::PlanItemTransition;
use crate::ids::{PlanItemDefinitionId, PlanItemInstanceId};
use crate::runtime::TransitionError;
use crate::runtime::state::{PlanItemEvent, PlanItemKindClass, PlanItemState};

/// A runtime instance of one plan item (task, stage, milestone, or event
/// listener).
///
/// The state is private: all mutation goes through
/// [`PlanItemInstance::transition`], which validates against the CMMN 1.1
/// transition tables (Stage/Task Table 8.8, EventListener/Milestone Table 8.11).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlanItemInstance {
    /// Unique identifier of this instance within its case.
    pub id: PlanItemInstanceId,
    /// The plan item definition this instantiates.
    pub definition_id: PlanItemDefinitionId,
    /// The enclosing stage instance; `None` for the root case plan instance.
    pub parent: Option<PlanItemInstanceId>,
    state: PlanItemState,
    kind_class: PlanItemKindClass,
    /// State held before the most recent suspension (Table 8.9 note 2:
    /// `parentResume` returns the child to it).
    pre_suspend: Option<PlanItemState>,
    /// When the instance record was created.
    pub created_at: DateTime<Utc>,
    /// Latest entry into `Active` (`start`, `manualStart`, `resume`,
    /// `reactivate`, `parentResume` to `Active`).
    pub started_at: Option<DateTime<Utc>>,
    /// When the instance completed; for a milestone, when it was achieved.
    pub completed_at: Option<DateTime<Utc>>,
    /// When the instance was terminated or exited.
    pub terminated_at: Option<DateTime<Utc>>,
    /// The party assigned to perform this item (M1 free-form).
    pub performer: Option<String>,
}

impl PlanItemInstance {
    /// Creates an instance in `Available` state (Table 8.8/8.11 `create`).
    pub fn new(
        id: PlanItemInstanceId,
        definition_id: PlanItemDefinitionId,
        parent: Option<PlanItemInstanceId>,
        kind_class: PlanItemKindClass,
        at: DateTime<Utc>,
    ) -> Self {
        Self {
            id,
            definition_id,
            parent,
            state: PlanItemState::Available,
            kind_class,
            pre_suspend: None,
            created_at: at,
            started_at: None,
            completed_at: None,
            terminated_at: None,
            performer: None,
        }
    }

    /// Creates a root case plan instance in `Active` state: the outermost
    /// stage skips `Available` on case creation (§8.4.1, Table 8.6 `create`).
    pub fn new_active(
        id: PlanItemInstanceId,
        definition_id: PlanItemDefinitionId,
        kind_class: PlanItemKindClass,
        at: DateTime<Utc>,
    ) -> Self {
        let mut instance = Self::new(id, definition_id, None, kind_class, at);
        instance.state = PlanItemState::Active;
        instance.started_at = Some(at);
        instance
    }

    /// The current state.
    pub fn state(&self) -> PlanItemState {
        self.state
    }

    /// The lifecycle class selecting this instance's transition table.
    pub fn kind_class(&self) -> PlanItemKindClass {
        self.kind_class
    }

    /// Whether the instance is in a terminal state (`Completed`, `Terminated`).
    pub fn is_terminal(&self) -> bool {
        self.state.is_terminal()
    }

    /// Applies a guarded transition.
    ///
    /// Validates `event` against the spec table for the instance's lifecycle
    /// class and current state; on success mutates state and timestamps and
    /// returns the observable standard events (Table 5.31) for sentry
    /// matching. Terminal and semi-terminal states reject everything except
    /// the rows that explicitly leave them (e.g. `exit` from `Failed`,
    /// `reactivate` from `Failed`, `reenable` from `Disabled`).
    ///
    /// Errors with [`TransitionError::InvalidTransition`] for illegal
    /// combinations. `Create` is owned by the constructors and `Close` by the
    /// case machine, so both are always rejected here.
    pub fn transition(
        &mut self,
        event: PlanItemEvent,
        at: DateTime<Utc>,
    ) -> Result<Vec<PlanItemTransition>, TransitionError> {
        if event == PlanItemEvent::Create || event == PlanItemEvent::Close {
            return Err(TransitionError::InvalidTransition {
                state: format!("{:?}", self.state),
                event: format!("{:?}", event),
            });
        }
        if event == PlanItemEvent::ParentResume {
            // Table 8.9 note 2: return to the state held before suspension.
            if self.state != PlanItemState::Suspended {
                return Err(self.invalid(event));
            }
            let fallback = match self.kind_class {
                PlanItemKindClass::StageTask => PlanItemState::Active,
                PlanItemKindClass::MilestoneListener => PlanItemState::Available,
            };
            let target = self.pre_suspend.take().unwrap_or(fallback);
            self.enter(target, at);
        } else {
            let Some((from, to)) = self.kind_class.rule(event) else {
                return Err(self.invalid(event));
            };
            if !from.contains(&self.state) {
                return Err(self.invalid(event));
            }
            if to == PlanItemState::Suspended {
                self.pre_suspend = Some(self.state);
            }
            self.enter(to, at);
        }
        Ok(vec![event.observable()])
    }

    /// Enters `to`, maintaining suspension memory and lifecycle timestamps.
    fn enter(&mut self, to: PlanItemState, at: DateTime<Utc>) {
        if to == PlanItemState::Suspended {
            self.pre_suspend = Some(self.state);
        } else if self.state == PlanItemState::Suspended {
            self.pre_suspend = None;
        }
        self.state = to;
        match to {
            PlanItemState::Active => self.started_at = Some(at),
            PlanItemState::Completed => self.completed_at = Some(at),
            PlanItemState::Terminated => self.terminated_at = Some(at),
            _ => {}
        }
    }

    fn invalid(&self, event: PlanItemEvent) -> TransitionError {
        TransitionError::InvalidTransition {
            state: format!("{:?}", self.state),
            event: format!("{:?}", event),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::new_uuid;
    use chrono::TimeZone;

    fn t(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 5, 9, minute, 0).unwrap()
    }

    fn instance(class: PlanItemKindClass) -> PlanItemInstance {
        PlanItemInstance::new(
            PlanItemInstanceId::new(new_uuid()),
            PlanItemDefinitionId::new("item"),
            None,
            class,
            t(0),
        )
    }

    fn task() -> PlanItemInstance {
        instance(PlanItemKindClass::StageTask)
    }

    fn milestone() -> PlanItemInstance {
        instance(PlanItemKindClass::MilestoneListener)
    }

    fn drive(item: &mut PlanItemInstance, events: &[PlanItemEvent], start: u32) {
        for (offset, event) in events.iter().enumerate() {
            item.transition(*event, t(start + offset as u32 + 1))
                .unwrap_or_else(|err| panic!("{event:?} should be legal: {err:?}"));
        }
    }

    #[test]
    fn stage_task_enable_manual_start_complete() {
        let mut item = task();
        drive(&mut item, &[PlanItemEvent::Enable], 0);
        assert_eq!(item.state(), PlanItemState::Enabled);
        drive(
            &mut item,
            &[PlanItemEvent::ManualStart, PlanItemEvent::Complete],
            5,
        );
        assert_eq!(item.state(), PlanItemState::Completed);
        assert_eq!(item.started_at, Some(t(6)));
        assert_eq!(item.completed_at, Some(t(7)));
    }

    #[test]
    fn stage_task_start_goes_straight_to_active() {
        let mut item = task();
        drive(&mut item, &[PlanItemEvent::Start], 0);
        assert_eq!(item.state(), PlanItemState::Active);
        assert_eq!(item.started_at, Some(t(1)));
    }

    #[test]
    fn stage_task_disable_and_reenable() {
        let mut item = task();
        drive(
            &mut item,
            &[PlanItemEvent::Enable, PlanItemEvent::Disable],
            0,
        );
        assert_eq!(item.state(), PlanItemState::Disabled);
        drive(&mut item, &[PlanItemEvent::Reenable], 5);
        assert_eq!(item.state(), PlanItemState::Enabled);
    }

    #[test]
    fn stage_task_suspend_resume_from_active() {
        let mut item = task();
        drive(
            &mut item,
            &[PlanItemEvent::Start, PlanItemEvent::Suspend],
            0,
        );
        assert_eq!(item.state(), PlanItemState::Suspended);
        drive(&mut item, &[PlanItemEvent::Resume], 5);
        assert_eq!(item.state(), PlanItemState::Active);
    }

    #[test]
    fn stage_task_exit_from_every_spec_source_state() {
        // Table 8.8 `exit` row: from all of {Available, Enabled, Disabled,
        // Suspended, Failed} (Active covered by terminate tests).
        let setups: &[(PlanItemState, &[PlanItemEvent])] = &[
            (PlanItemState::Available, &[]),
            (PlanItemState::Enabled, &[PlanItemEvent::Enable]),
            (
                PlanItemState::Disabled,
                &[PlanItemEvent::Enable, PlanItemEvent::Disable],
            ),
            (
                PlanItemState::Suspended,
                &[PlanItemEvent::Start, PlanItemEvent::Suspend],
            ),
            (
                PlanItemState::Failed,
                &[PlanItemEvent::Start, PlanItemEvent::Fault],
            ),
        ];
        for (expected_from, events) in setups {
            let mut item = task();
            drive(&mut item, events, 0);
            assert_eq!(item.state(), *expected_from);
            item.transition(PlanItemEvent::Exit, t(9)).unwrap();
            assert_eq!(item.state(), PlanItemState::Terminated);
            assert_eq!(item.terminated_at, Some(t(9)));
        }
    }

    #[test]
    fn stage_task_fault_and_reactivate() {
        let mut item = task();
        drive(&mut item, &[PlanItemEvent::Start, PlanItemEvent::Fault], 0);
        assert_eq!(item.state(), PlanItemState::Failed);
        drive(&mut item, &[PlanItemEvent::Reactivate], 5);
        assert_eq!(item.state(), PlanItemState::Active);
    }

    #[test]
    fn stage_task_parent_suspend_then_resume_restores_pre_suspend_state() {
        for (events, expected) in [
            (&[][..], PlanItemState::Available),
            (&[PlanItemEvent::Enable][..], PlanItemState::Enabled),
            (
                &[PlanItemEvent::Enable, PlanItemEvent::Disable][..],
                PlanItemState::Disabled,
            ),
            (&[PlanItemEvent::Start][..], PlanItemState::Active),
        ] {
            let mut item = task();
            drive(&mut item, events, 0);
            item.transition(PlanItemEvent::ParentSuspend, t(8)).unwrap();
            assert_eq!(item.state(), PlanItemState::Suspended);
            item.transition(PlanItemEvent::ParentResume, t(9)).unwrap();
            assert_eq!(item.state(), expected);
        }
    }

    #[test]
    fn stage_task_illegal_transitions_rejected() {
        let cases: Vec<(PlanItemState, Vec<PlanItemEvent>, PlanItemEvent)> = vec![
            (PlanItemState::Available, vec![], PlanItemEvent::Complete),
            (PlanItemState::Available, vec![], PlanItemEvent::Suspend),
            (PlanItemState::Available, vec![], PlanItemEvent::Resume),
            (PlanItemState::Available, vec![], PlanItemEvent::Disable),
            (PlanItemState::Available, vec![], PlanItemEvent::ManualStart),
            (PlanItemState::Available, vec![], PlanItemEvent::Occur),
            (
                PlanItemState::Enabled,
                vec![PlanItemEvent::Enable],
                PlanItemEvent::Start,
            ),
            (
                PlanItemState::Enabled,
                vec![PlanItemEvent::Enable],
                PlanItemEvent::Suspend,
            ),
            (
                PlanItemState::Enabled,
                vec![PlanItemEvent::Enable],
                PlanItemEvent::Complete,
            ),
            (
                PlanItemState::Active,
                vec![PlanItemEvent::Start],
                PlanItemEvent::Enable,
            ),
            (
                PlanItemState::Active,
                vec![PlanItemEvent::Start],
                PlanItemEvent::Disable,
            ),
            (
                PlanItemState::Active,
                vec![PlanItemEvent::Start],
                PlanItemEvent::Reenable,
            ),
            (
                PlanItemState::Suspended,
                vec![PlanItemEvent::Start, PlanItemEvent::Suspend],
                PlanItemEvent::Suspend,
            ),
            (
                PlanItemState::Disabled,
                vec![PlanItemEvent::Enable, PlanItemEvent::Disable],
                PlanItemEvent::Start,
            ),
            (
                PlanItemState::Completed,
                vec![PlanItemEvent::Start, PlanItemEvent::Complete],
                PlanItemEvent::Exit,
            ),
            (
                PlanItemState::Completed,
                vec![PlanItemEvent::Start, PlanItemEvent::Complete],
                PlanItemEvent::Suspend,
            ),
            (
                PlanItemState::Terminated,
                vec![PlanItemEvent::Start, PlanItemEvent::Terminate],
                PlanItemEvent::Exit,
            ),
            (
                PlanItemState::Terminated,
                vec![PlanItemEvent::Start, PlanItemEvent::Terminate],
                PlanItemEvent::Reactivate,
            ),
            (
                PlanItemState::Failed,
                vec![PlanItemEvent::Start, PlanItemEvent::Fault],
                PlanItemEvent::Complete,
            ),
            (
                PlanItemState::Failed,
                vec![PlanItemEvent::Start, PlanItemEvent::Fault],
                PlanItemEvent::ParentSuspend,
            ),
        ];
        for (expected_state, setup, event) in cases {
            let mut item = task();
            drive(&mut item, &setup, 0);
            assert_eq!(item.state(), expected_state);
            let err = item.transition(event, t(9)).unwrap_err();
            assert_eq!(
                err,
                TransitionError::InvalidTransition {
                    state: format!("{expected_state:?}"),
                    event: format!("{event:?}")
                }
            );
        }
    }

    #[test]
    fn create_and_close_are_never_valid_plan_item_transitions() {
        for class in [
            PlanItemKindClass::StageTask,
            PlanItemKindClass::MilestoneListener,
        ] {
            let mut item = instance(class);
            for event in [PlanItemEvent::Create, PlanItemEvent::Close] {
                assert!(item.transition(event, t(1)).is_err());
            }
        }
    }

    #[test]
    fn milestone_lifecycle_occur_suspend_resume_terminate() {
        let mut item = milestone();
        item.transition(PlanItemEvent::Occur, t(1)).unwrap();
        assert_eq!(item.state(), PlanItemState::Completed);
        assert_eq!(item.completed_at, Some(t(1)));
        assert!(item.is_terminal());

        let mut item = milestone();
        item.transition(PlanItemEvent::Suspend, t(1)).unwrap();
        assert_eq!(item.state(), PlanItemState::Suspended);
        item.transition(PlanItemEvent::Resume, t(2)).unwrap();
        assert_eq!(item.state(), PlanItemState::Available);
        item.transition(PlanItemEvent::Terminate, t(3)).unwrap();
        assert_eq!(item.state(), PlanItemState::Terminated);

        let mut item = milestone();
        item.transition(PlanItemEvent::Suspend, t(1)).unwrap();
        // Table 8.11 `parent terminate` row: from {Available, Suspended}.
        item.transition(PlanItemEvent::Terminate, t(2)).unwrap();
        assert_eq!(item.state(), PlanItemState::Terminated);
    }

    #[test]
    fn milestone_parent_suspend_and_resume() {
        // Table 8.9 propagates suspension into EventListener/Milestone
        // children as plain `suspend` (their right-hand column).
        let mut item = milestone();
        item.transition(PlanItemEvent::Suspend, t(1)).unwrap();
        assert_eq!(item.state(), PlanItemState::Suspended);
        item.transition(PlanItemEvent::Resume, t(2)).unwrap();
        assert_eq!(item.state(), PlanItemState::Available);
        assert!(item.transition(PlanItemEvent::ParentSuspend, t(3)).is_err());
    }

    #[test]
    fn milestone_illegal_transitions_rejected() {
        let cases: Vec<(Vec<PlanItemEvent>, PlanItemEvent)> = vec![
            (vec![], PlanItemEvent::Enable),
            (vec![], PlanItemEvent::Start),
            (vec![], PlanItemEvent::Complete),
            (vec![], PlanItemEvent::Disable),
            (vec![], PlanItemEvent::Fault),
            (vec![], PlanItemEvent::Reactivate),
            (vec![], PlanItemEvent::Exit),
            (vec![PlanItemEvent::Suspend], PlanItemEvent::Occur),
            (vec![PlanItemEvent::Suspend], PlanItemEvent::Enable),
        ];
        for (setup, event) in cases {
            let mut item = milestone();
            drive(&mut item, &setup, 0);
            assert!(
                item.transition(event, t(9)).is_err(),
                "{event:?} must be illegal"
            );
        }
    }

    #[test]
    fn event_listener_shares_the_milestone_table() {
        let mut listener = instance(PlanItemKindClass::MilestoneListener);
        listener.transition(PlanItemEvent::Suspend, t(1)).unwrap();
        listener.transition(PlanItemEvent::Resume, t(2)).unwrap();
        listener.transition(PlanItemEvent::Occur, t(3)).unwrap();
        assert_eq!(listener.state(), PlanItemState::Completed);
    }

    #[test]
    fn transition_returns_the_observable_standard_event() {
        let mut item = task();
        let observables = item
            .transition(PlanItemEvent::Enable, t(1))
            .unwrap()
            .into_iter()
            .chain(item.transition(PlanItemEvent::ManualStart, t(2)).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            observables,
            vec![PlanItemTransition::Enable, PlanItemTransition::ManualStart]
        );
    }
}
