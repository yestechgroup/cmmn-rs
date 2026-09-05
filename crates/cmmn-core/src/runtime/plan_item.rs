//! A runtime instance of a plan item, with its guarded state machine.

use chrono::{DateTime, Utc};
use xstate_core::{ActionRegistry, GuardRegistry, Interpreter, MockClock, StateValue};

use crate::definition::PlanItemTransition;
use crate::ids::{PlanItemDefinitionId, PlanItemInstanceId};
use crate::runtime::TransitionError;
use crate::runtime::state::{PlanItemEvent, PlanItemKindClass, PlanItemState};
use crate::state_machine::{cmmn_state_to_value, event_payload, machine_for, value_to_cmmn_state};

/// A runtime instance of one plan item (task, stage, milestone, or event
/// listener).
///
/// The state is private: all mutation goes through
/// [`PlanItemInstance::transition`], which validates against the CMMN 1.1
/// transition tables (Stage/Task Table 8.8, EventListener/Milestone Table
/// 8.11). The transition decisions are made by the restingstate
/// [`Interpreter`] over the lifecycle machines in `crate::state_machine`; the
/// machine's [`StateValue`] is the authoritative runtime representation, and
/// [`PlanItemState`] is its typed projection (the two serialize identically —
/// both as `"Available"`, `"Active"`, ...).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlanItemInstance {
    /// Unique identifier of this instance within its case.
    pub id: PlanItemInstanceId,
    /// The plan item definition this instantiates.
    pub definition_id: PlanItemDefinitionId,
    /// The enclosing stage instance; `None` for the root case plan instance.
    pub parent: Option<PlanItemInstanceId>,
    /// The current machine state — always an atomic value naming one of the
    /// eight [`PlanItemState`]s (plan item machines are flat; Compound and
    /// Parallel values would indicate corrupted persistence). Kept as the
    /// field name `state` with the identical serde shape of the old enum.
    /// Deserialization rejects any value the lifecycles never produce, so a
    /// corrupted persisted snapshot fails to load rather than projecting to a
    /// wrong state.
    #[serde(deserialize_with = "crate::state_machine::deserialize_plan_item_state")]
    state: StateValue,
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
            state: cmmn_state_to_value(PlanItemState::Available),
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
        instance.state = cmmn_state_to_value(PlanItemState::Active);
        instance.started_at = Some(at);
        instance
    }

    /// The current state — the typed projection of the machine value.
    ///
    /// The projection is total for every state the lifecycles produce.
    /// Persisted snapshots are validated at deserialize time (unknown atomic
    /// names and `Compound`/`Parallel` values are rejected), so a live
    /// instance always holds one of the eight states; the `Available` fallback
    /// below is defense-in-depth only and unreachable in practice.
    pub fn state(&self) -> PlanItemState {
        value_to_cmmn_state(&self.state).unwrap_or(PlanItemState::Available)
    }

    /// The lifecycle class selecting this instance's transition table.
    pub fn kind_class(&self) -> PlanItemKindClass {
        self.kind_class
    }

    /// Whether the instance is in a terminal state (`Completed`, `Terminated`).
    pub fn is_terminal(&self) -> bool {
        self.state().is_terminal()
    }

    /// Applies a guarded transition.
    ///
    /// Validates `event` against the spec machine for the instance's lifecycle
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
        if matches!(event, PlanItemEvent::Create | PlanItemEvent::Close) {
            return Err(self.invalid(event));
        }
        if event == PlanItemEvent::ParentResume {
            // Table 8.9 note 2: return to the state held before suspension.
            // The target is dynamic, so this row lives in code rather than on
            // the machines (which carry only static targets).
            if self.state() != PlanItemState::Suspended {
                return Err(self.invalid(event));
            }
            let fallback = match self.kind_class {
                PlanItemKindClass::StageTask => PlanItemState::Active,
                PlanItemKindClass::MilestoneListener => PlanItemState::Available,
            };
            let target = self.pre_suspend.take().unwrap_or(fallback);
            self.enter_value(cmmn_state_to_value(target), at);
            return Ok(vec![event.observable()]);
        }
        // Decision by the restingstate interpreter over the class machine: a
        // fresh interpreter per call (it is stateless w.r.t. the transition —
        // its RefCell caches are inert for these flat, guard/action/delay-free
        // machines — and it is not `Sync`, so it cannot be cached). The
        // machines are condition-free (Table 8.8/8.11 carry no guards or
        // actions), so the registries handed to `send_with_registry` stay
        // empty: a missing guard defaults to TRUE and a missing action is a
        // no-op, which reproduces exactly the "always legal, no side effects"
        // behavior the old always-true/no-op closures gave. Routing through
        // restingstate's registry seam (not ad-hoc closures) keeps the
        // boundary such that a future machine with named guards/actions — e.g.
        // a restingstate-backed sentry or entry-decision machine — resolves
        // them through this same path. `send_with_registry` returns
        // `Some(target)` when the (event, source) pair is legal and `None`
        // otherwise.
        let machine = machine_for(self.kind_class);
        let interpreter = Interpreter::new(machine.clone());
        let mut context = serde_json::json!({});
        let payload = event_payload(event);
        let guards = GuardRegistry::new();
        let actions = ActionRegistry::new();
        let clock = MockClock::new(0);
        let Some(next) = interpreter.send_with_registry(
            &self.state,
            &payload,
            &mut context,
            &guards,
            &actions,
            &clock,
        ) else {
            return Err(self.invalid(event));
        };
        self.enter_value(next, at);
        Ok(vec![event.observable()])
    }

    /// Adopts a machine-produced target state, maintaining suspension memory
    /// and lifecycle timestamps. `next` is always an atomic value naming one
    /// of the eight plan item states — the machine transitions only ever
    /// target these (their tables are built from `plan_item_state_name`).
    fn enter_value(&mut self, next: StateValue, at: DateTime<Utc>) {
        let to = value_to_cmmn_state(&next);
        match to {
            Some(PlanItemState::Suspended) => self.pre_suspend = Some(self.state()),
            Some(_) if self.state() == PlanItemState::Suspended => self.pre_suspend = None,
            // `None` (a non-atomic or unknown target) is unreachable for
            // machine-produced values; `self.state()` falls back to
            // `Available` and timestamps below are simply not advanced.
            _ => {}
        }
        self.state = next;
        match to {
            Some(PlanItemState::Active) => self.started_at = Some(at),
            Some(PlanItemState::Completed) => self.completed_at = Some(at),
            Some(PlanItemState::Terminated) => self.terminated_at = Some(at),
            // Suspended, Enabled, Disabled, Failed, Available: no timestamp.
            _ => {}
        }
    }

    fn invalid(&self, event: PlanItemEvent) -> TransitionError {
        TransitionError::InvalidTransition {
            state: format!("{:?}", self.state()),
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

    fn fixed_task() -> PlanItemInstance {
        PlanItemInstance::new(
            PlanItemInstanceId::new("inst-a"),
            PlanItemDefinitionId::new("task_a"),
            None,
            PlanItemKindClass::StageTask,
            t(0),
        )
    }

    /// The `state`/`pre_suspend` fields serialize byte-identically to the
    /// pre-restingstate format: `StateValue::Atomic("Active")` renders as the
    /// enum-derived `"Active"`, and the field set/order is unchanged. The
    /// expected strings below are the literal JSON the hand-rolled tables
    /// produced.
    #[test]
    fn instance_json_keeps_the_old_state_field_shape() {
        let fresh = fixed_task();
        assert_eq!(
            serde_json::to_string(&fresh).unwrap(),
            r#"{"id":"inst-a","definition_id":"task_a","parent":null,"state":"Available","kind_class":"StageTask","pre_suspend":null,"created_at":"2026-09-05T09:00:00Z","started_at":null,"completed_at":null,"terminated_at":null,"performer":null}"#
        );

        let mut suspended = fixed_task();
        suspended.transition(PlanItemEvent::Start, t(1)).unwrap();
        suspended.transition(PlanItemEvent::Suspend, t(2)).unwrap();
        assert_eq!(
            serde_json::to_string(&suspended).unwrap(),
            r#"{"id":"inst-a","definition_id":"task_a","parent":null,"state":"Suspended","kind_class":"StageTask","pre_suspend":"Active","created_at":"2026-09-05T09:00:00Z","started_at":"2026-09-05T09:01:00Z","completed_at":null,"terminated_at":null,"performer":null}"#
        );

        let mut resumed = suspended.clone();
        resumed.transition(PlanItemEvent::Resume, t(3)).unwrap();
        assert_eq!(
            serde_json::to_string(&resumed).unwrap(),
            r#"{"id":"inst-a","definition_id":"task_a","parent":null,"state":"Active","kind_class":"StageTask","pre_suspend":null,"created_at":"2026-09-05T09:00:00Z","started_at":"2026-09-05T09:03:00Z","completed_at":null,"terminated_at":null,"performer":null}"#
        );

        // Old persisted snapshots deserialize into the same instance...
        let parsed: PlanItemInstance =
            serde_json::from_str(r#"{"id":"inst-a","definition_id":"task_a","parent":null,"state":"Suspended","kind_class":"StageTask","pre_suspend":"Active","created_at":"2026-09-05T09:00:00Z","started_at":"2026-09-05T09:01:00Z","completed_at":null,"terminated_at":null,"performer":null}"#)
                .unwrap();
        assert_eq!(parsed, suspended);
        // ...and re-serialize byte-identically.
        assert_eq!(
            serde_json::to_string(&parsed).unwrap(),
            serde_json::to_string(&suspended).unwrap()
        );
        // A resumed copy loaded from the old snapshot behaves identically.
        let mut parsed = parsed;
        parsed.transition(PlanItemEvent::Resume, t(3)).unwrap();
        assert_eq!(parsed.state(), PlanItemState::Active);
        assert_eq!(parsed.started_at, Some(t(3)));
        assert_eq!(parsed.pre_suspend, None);
    }

    #[test]
    fn corrupted_state_field_is_rejected_at_deserialize_time() {
        // The old derived enum Deserialize rejected unknown variant names; a
        // corrupt `state` must fail to load rather than silently projecting to
        // a wrong state.
        for corrupt in [
            r#"{"id":"inst-a","definition_id":"task_a","parent":null,"state":"Banana","kind_class":"StageTask","pre_suspend":null,"created_at":"2026-09-05T09:00:00Z","started_at":null,"completed_at":null,"terminated_at":null,"performer":null}"#,
            // Compound/Parallel values never appear in the flat lifecycle.
            r#"{"id":"inst-a","definition_id":"task_a","parent":null,"state":{"root":"Active"},"kind_class":"StageTask","pre_suspend":null,"created_at":"2026-09-05T09:00:00Z","started_at":null,"completed_at":null,"terminated_at":null,"performer":null}"#,
        ] {
            assert!(
                serde_json::from_str::<PlanItemInstance>(corrupt).is_err(),
                "corrupt state must not deserialize: {corrupt}"
            );
        }
    }

    #[test]
    fn milestone_instance_json_keeps_the_old_state_field_shape() {
        let mut item = instance(PlanItemKindClass::MilestoneListener);
        item.transition(PlanItemEvent::Occur, t(1)).unwrap();
        assert_eq!(item.state(), PlanItemState::Completed);
        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&item).unwrap()).unwrap();
        assert_eq!(value["state"], "Completed");
        assert_eq!(value["kind_class"], "MilestoneListener");
        assert_eq!(value["pre_suspend"], serde_json::Value::Null);
        assert_eq!(value["completed_at"], "2026-09-05T09:01:00Z");
    }

    /// Every (event, source) pair the spec tables declare legal drives the
    /// instance to the same target as the removed hand-written tables, and
    /// every pair the tables do not declare yields
    /// [`TransitionError::InvalidTransition`]. The expected rows below are
    /// transcribed directly from the spec (docs/spec-notes.md §2.1/§2.3) —
    /// the same data the old `STAGE_TASK_RULES`/`MILESTONE_LISTENER_RULES`
    /// constants carried.
    #[test]
    fn machine_decisions_cover_the_spec_tables_exactly() {
        check_spec_table(
            PlanItemKindClass::StageTask,
            &STAGE_TASK_SPEC_ROWS,
            &STAGE_TASK_SPEC_STATES,
        );
        check_spec_table(
            PlanItemKindClass::MilestoneListener,
            &MILESTONE_SPEC_ROWS,
            &MILESTONE_SPEC_STATES,
        );
    }

    fn check_spec_table(
        class: PlanItemKindClass,
        rows: &[(PlanItemEvent, &[PlanItemState], PlanItemState)],
        states: &[PlanItemState],
    ) {
        // The 14 events `transition` decides via the machines (all 17 spec
        // values except `create`/`close`, which are rejected before the
        // machines, and `parentResume`, whose dynamic target is handled in
        // code — all three are pinned by dedicated tests below).
        const EVENTS: &[PlanItemEvent] = &[
            PlanItemEvent::Enable,
            PlanItemEvent::Start,
            PlanItemEvent::ManualStart,
            PlanItemEvent::Disable,
            PlanItemEvent::Reenable,
            PlanItemEvent::Suspend,
            PlanItemEvent::Resume,
            PlanItemEvent::Complete,
            PlanItemEvent::Terminate,
            PlanItemEvent::Exit,
            PlanItemEvent::Fault,
            PlanItemEvent::Reactivate,
            PlanItemEvent::ParentSuspend,
            PlanItemEvent::Occur,
        ];
        for event in EVENTS {
            for source in states {
                let mut item = instance(class);
                item.state = cmmn_state_to_value(*source);
                item.pre_suspend = None;
                let expected = rows
                    .iter()
                    .find(|(row_event, _, _)| row_event == event)
                    .and_then(|(_, from, to)| {
                        if from.contains(source) {
                            Some(*to)
                        } else {
                            None
                        }
                    });
                match expected {
                    Some(target) => {
                        assert_eq!(
                            item.transition(*event, t(9)),
                            Ok(vec![event.observable()]),
                            "{class:?} {source:?} --{event:?}-> must be legal"
                        );
                        assert_eq!(item.state(), target, "{class:?} {source:?} --{event:?}->");
                    }
                    None => {
                        assert!(
                            item.transition(*event, t(9)).is_err(),
                            "{class:?} {source:?} --{event:?}-> must be illegal"
                        );
                    }
                }
            }
        }
    }

    use crate::runtime::state::PlanItemState as S;

    const STAGE_TASK_SPEC_STATES: &[S] = &[
        S::Available,
        S::Enabled,
        S::Disabled,
        S::Active,
        S::Suspended,
        S::Failed,
        S::Completed,
        S::Terminated,
    ];

    const MILESTONE_SPEC_STATES: &[S] = &[S::Available, S::Suspended, S::Completed, S::Terminated];

    type Row = (PlanItemEvent, &'static [S], S);
    const STAGE_TASK_SPEC_ROWS: &[Row] = &[
        (PlanItemEvent::Enable, &[S::Available], S::Enabled),
        (PlanItemEvent::Start, &[S::Available], S::Active),
        (PlanItemEvent::ManualStart, &[S::Enabled], S::Active),
        (PlanItemEvent::Disable, &[S::Enabled], S::Disabled),
        (PlanItemEvent::Reenable, &[S::Disabled], S::Enabled),
        (PlanItemEvent::Suspend, &[S::Active], S::Suspended),
        (PlanItemEvent::Resume, &[S::Suspended], S::Active),
        (PlanItemEvent::Complete, &[S::Active], S::Completed),
        (PlanItemEvent::Terminate, &[S::Active], S::Terminated),
        (
            PlanItemEvent::Exit,
            &[
                S::Available,
                S::Enabled,
                S::Disabled,
                S::Active,
                S::Suspended,
                S::Failed,
            ],
            S::Terminated,
        ),
        (PlanItemEvent::Fault, &[S::Active], S::Failed),
        (PlanItemEvent::Reactivate, &[S::Failed], S::Active),
        (
            PlanItemEvent::ParentSuspend,
            &[S::Available, S::Enabled, S::Disabled, S::Active],
            S::Suspended,
        ),
    ];

    const MILESTONE_SPEC_ROWS: &[Row] = &[
        (PlanItemEvent::Occur, &[S::Available], S::Completed),
        (PlanItemEvent::Suspend, &[S::Available], S::Suspended),
        (PlanItemEvent::Resume, &[S::Suspended], S::Available),
        (
            PlanItemEvent::Terminate,
            &[S::Available, S::Suspended],
            S::Terminated,
        ),
    ];
}
