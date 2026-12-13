//! A runtime instance of a plan item, with its guarded state machine.

use chrono::{DateTime, Utc};
use restingstate_core::interpreter::PersistError;
use restingstate_core::{ActionRegistry, GuardRegistry, Interpreter, MockClock, StateValue};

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

    /// Produces a restingstate *persisted snapshot* of this instance's machine
    /// state: the versioned envelope `{value, context, history, entry_times,
    /// version}` that [`restingstate_core::Interpreter::persisted_snapshot`] emits
    /// for an interpreter of the instance's lifecycle machine sitting at the
    /// current [`StateValue`].
    ///
    /// The envelope is produced through a fresh [`Interpreter`] of the class
    /// machine — the same shape [`PlanItemInstance::transition`] builds — so it
    /// is exactly what restingstate persists. For the current flat lifecycles
    /// the content beyond `value` is inert: the machines declare no context
    /// fields, no history pseudostates, and no `delay_ms` transitions, so
    /// `context` is `{}`, `history` is `{}`, and restingstate never consults
    /// `entry_times`. The `value` (the atomic state, e.g. `"Active"`) is the
    /// one piece of machine state an instance carries, and `restore_persisted`
    /// validates it against the machine on restore (see
    /// [`PlanItemInstance::restore_restingstate_snapshot`]).
    ///
    /// This is the restingstate seam of the persistence boundary: a future
    /// lifecycle machine that keeps restingstate-side history/entry times
    /// (delays, compound or history states) roundtrips losslessly through this
    /// same envelope. The repository's on-disk format deliberately does *not*
    /// switch to per-instance envelopes while the machines are flat (DESIGN.md
    /// "Persistence"), so the whole-instance serde `state` field remains the
    /// interchange format and this method is the restingstate-faithful
    /// projection that exercises the boundary.
    pub fn restingstate_snapshot(&self) -> serde_json::Value {
        let interpreter = Interpreter::new(machine_for(self.kind_class).clone());
        interpreter.persisted_snapshot(&self.state, &serde_json::json!({}))
    }

    /// Restores this instance's machine state from a restingstate *persisted
    /// snapshot*, validating `snapshot` against the instance's lifecycle
    /// machine.
    ///
    /// Delegates to [`restingstate_core::Interpreter::restore_persisted`] over a
    /// fresh interpreter of the class machine, which rejects an unsupported
    /// snapshot `version` ([`PersistError::UnsupportedVersion`]), a missing
    /// `value` ([`PersistError::MissingValue`]), a `value` that is not a state
    /// of the machine ([`PersistError::InvalidStateValue`] — including an
    /// atomic name this instance's lifecycle never produces, e.g. `Enabled` on
    /// a Milestone/EventListener machine), and malformed or machine-invalid
    /// `history`/`entry_times` ([`PersistError::InvalidHistory`],
    /// [`PersistError::InvalidEntryTimes`], [`PersistError::HistoryTargetInvalid`]).
    /// On success the validated machine value is adopted as the instance's
    /// state. This mirrors the strict-load property of the serde `state` field
    /// (`crate::state_machine::deserialize_plan_item_state`): a corrupt
    /// persisted snapshot fails to restore instead of silently projecting to a
    /// wrong state.
    ///
    /// CMMN side data — the instance id, lifecycle timestamps, and the
    /// pre-suspension memory behind Table 8.9 note 2 (`parentResume`) — is
    /// **not** part of the restingstate envelope and is left untouched; a full
    /// instance restore (the repository path) keeps using whole-instance serde,
    /// of which this method is the machine-state projection.
    pub fn restore_restingstate_snapshot(
        &mut self,
        snapshot: &serde_json::Value,
    ) -> Result<(), PersistError> {
        let interpreter = Interpreter::new(machine_for(self.kind_class).clone());
        let (state, _context) = interpreter.restore_persisted(snapshot)?;
        // `restore_persisted` already validated `state` against the machine's
        // state nodes (which are exactly the lifecycle states of the class);
        // keep the typed projection as a final gate so only states the engine
        // can name are ever adopted.
        let Some(state) = value_to_cmmn_state(&state) else {
            return Err(PersistError::InvalidStateValue(format!(
                "state value {state:?} is not a plan item lifecycle state"
            )));
        };
        self.state = cmmn_state_to_value(state);
        Ok(())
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

    // -----------------------------------------------------------------------
    // Restingstate persisted-snapshot seam (DESIGN.md "Persistence"):
    // PlanItemInstance::restingstate_snapshot / restore_restingstate_snapshot
    // -----------------------------------------------------------------------

    /// The restingstate snapshot of `item` roundtrips through restingstate's
    /// own `restore_persisted`: value + context come back unchanged, and an
    /// interpreter restored from the serialized envelope re-persists the very
    /// same snapshot (serialize → restore → serialize idempotence).
    fn assert_snapshot_roundtrips(item: &PlanItemInstance) {
        let snapshot = item.restingstate_snapshot();
        assert_eq!(snapshot["version"].as_u64(), Some(1));
        assert_eq!(snapshot["context"], serde_json::json!({}));
        // Serialize to text and back, then restore on the class machine.
        let text = serde_json::to_string(&snapshot).unwrap();
        let reparsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reparsed, snapshot);
        let interpreter = Interpreter::new(machine_for(item.kind_class).clone());
        let (value, context) = interpreter.restore_persisted(&reparsed).unwrap();
        assert_eq!(
            value,
            cmmn_state_to_value(item.state()),
            "restored machine value equals the instance's current state"
        );
        assert_eq!(context, serde_json::json!({}));
        // The restored interpreter re-persists the identical envelope.
        assert_eq!(interpreter.persisted_snapshot(&value, &context), snapshot);
    }

    #[test]
    fn restingstate_snapshot_roundtrips_in_every_lifecycle_state() {
        // Stage/Task (Table 8.8): all eight states reached via legal
        // transitions, plus the root-style Active start.
        let setups: &[(PlanItemState, &[PlanItemEvent])] = &[
            (PlanItemState::Available, &[]),
            (PlanItemState::Enabled, &[PlanItemEvent::Enable]),
            (PlanItemState::Active, &[PlanItemEvent::Start]),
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
            (
                PlanItemState::Completed,
                &[PlanItemEvent::Start, PlanItemEvent::Complete],
            ),
            (
                PlanItemState::Terminated,
                &[PlanItemEvent::Start, PlanItemEvent::Terminate],
            ),
        ];
        for (expected, events) in setups {
            let mut item = task();
            drive(&mut item, events, 0);
            assert_eq!(item.state(), *expected);
            assert_snapshot_roundtrips(&item);
        }
        // Milestone/EventListener (Table 8.11): the four lifecycle states.
        let setups: &[(PlanItemState, &[PlanItemEvent])] = &[
            (PlanItemState::Available, &[]),
            (PlanItemState::Suspended, &[PlanItemEvent::Suspend]),
            (PlanItemState::Completed, &[PlanItemEvent::Occur]),
            (PlanItemState::Terminated, &[PlanItemEvent::Terminate]),
        ];
        for (expected, events) in setups {
            let mut item = milestone();
            drive(&mut item, events, 0);
            assert_eq!(item.state(), *expected);
            assert_snapshot_roundtrips(&item);
        }
    }

    #[test]
    fn restore_restingstate_snapshot_adopts_the_validated_machine_value() {
        let mut source = task();
        drive(
            &mut source,
            &[PlanItemEvent::Enable, PlanItemEvent::ManualStart],
            0,
        );
        assert_eq!(source.state(), PlanItemState::Active);
        let snapshot = source.restingstate_snapshot();

        // A fresh instance adopts the restored machine value...
        let mut target = task();
        assert_eq!(target.state(), PlanItemState::Available);
        target.restore_restingstate_snapshot(&snapshot).unwrap();
        assert_eq!(target.state(), PlanItemState::Active);
        // ...and keeps working from the adopted state.
        drive(&mut target, &[PlanItemEvent::Complete], 10);
        assert_eq!(target.state(), PlanItemState::Completed);

        // A corrupt snapshot is rejected and leaves the instance untouched.
        let mut corrupt = snapshot;
        corrupt["value"] = serde_json::json!("Banana");
        assert!(matches!(
            target.restore_restingstate_snapshot(&corrupt),
            Err(PersistError::InvalidStateValue(_))
        ));
        assert_eq!(target.state(), PlanItemState::Completed);
    }

    #[test]
    fn restore_rejects_unknown_states_wrong_version_and_invalid_machine_data() {
        let mut item = task();
        drive(&mut item, &[PlanItemEvent::Start], 0); // Active
        let snapshot = item.restingstate_snapshot();
        let class_machine = || Interpreter::new(machine_for(PlanItemKindClass::StageTask).clone());

        // Unknown state name — the mirror of the strict-load property (the
        // serde `state` field rejects "Banana" at deserialize time the same
        // way).
        let mut corrupt = snapshot.clone();
        corrupt["value"] = serde_json::json!("Banana");
        assert!(matches!(
            class_machine().restore_persisted(&corrupt),
            Err(PersistError::InvalidStateValue(_))
        ));
        assert!(matches!(
            item.restore_restingstate_snapshot(&corrupt),
            Err(PersistError::InvalidStateValue(_))
        ));

        // Unsupported snapshot version.
        let mut corrupt = snapshot.clone();
        corrupt["version"] = serde_json::json!(2);
        assert!(matches!(
            class_machine().restore_persisted(&corrupt),
            Err(PersistError::UnsupportedVersion(2))
        ));

        // Missing value.
        let mut corrupt = snapshot.clone();
        corrupt.as_object_mut().unwrap().remove("value");
        assert!(matches!(
            class_machine().restore_persisted(&corrupt),
            Err(PersistError::MissingValue)
        ));

        // Malformed history (must be an object mapping node names to recorded
        // state values).
        let mut corrupt = snapshot.clone();
        corrupt["history"] = serde_json::json!("not-a-history-map");
        assert!(matches!(
            class_machine().restore_persisted(&corrupt),
            Err(PersistError::InvalidHistory(_))
        ));

        // History recording a state the machine cannot hold: the flat states
        // are atomic leaves with no children scope (the machines declare no
        // history pseudostates), so any recorded value is invalid.
        let mut corrupt = snapshot.clone();
        corrupt["history"] = serde_json::json!({ "Available": "Active" });
        assert!(matches!(
            class_machine().restore_persisted(&corrupt),
            Err(PersistError::HistoryTargetInvalid(_))
        ));

        // Malformed entry_times (values are u64 milliseconds).
        let mut corrupt = snapshot.clone();
        corrupt["entry_times"] = serde_json::json!({ "Active": "soon" });
        assert!(matches!(
            class_machine().restore_persisted(&corrupt),
            Err(PersistError::InvalidEntryTimes(_))
        ));

        // A value of the *other* lifecycle machine is not a state of this one:
        // "Enabled" (Stage/Task, Table 8.8) does not exist on the
        // Milestone/EventListener machine (Table 8.11).
        let mut milestone_snapshot = snapshot;
        milestone_snapshot["value"] = serde_json::json!("Enabled");
        let mut milestone_item = milestone();
        assert!(matches!(
            milestone_item.restore_restingstate_snapshot(&milestone_snapshot),
            Err(PersistError::InvalidStateValue(_))
        ));
        assert_eq!(milestone_item.state(), PlanItemState::Available);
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
