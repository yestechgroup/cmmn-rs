//! Plan-item lifecycle machines built on the restingstate statechart kernel.
//!
//! The hand-rolled transition tables used to live next to the runtime states;
//! they are now expressed as flat [`Machine`]s — Stage/Task per CMMN 1.1
//! Table 8.8, EventListener/Milestone per Table 8.11 (see `docs/spec-notes.md`)
//! — and decided by `restingstate_core::Interpreter::send_with_registry` (the
//! registries stay empty: the machines carry no guards or actions, so a
//! missing guard defaults TRUE). [`PlanItemState`]
//! remains the canonical typed projection the engine matches on; the
//! [`StateValue`] inside a plan item instance is the machine's authoritative
//! runtime representation and serializes byte-identically (an atomic whose
//! name is the variant name, e.g. `"Available"`).
//!
//! The machines are flat: every state is a `StateType::Atomic` leaf with no
//! entry/exit actions, guards, delays, or children. The interpreter's
//! always/after/completion resolution is therefore inert (there are no
//! `""`-event, `delay_ms`, `on_done`, or compound/final constructs to fire),
//! so `send_with_registry` returns `Some(target)` for a legal (event, source)
//! pair and `None` for an illegal one.

use std::sync::OnceLock;

use restingstate_core::StateValue;
use serde::Deserialize as _;
use xstate_ir::{ContextSchema, Machine, StateNode, StateType, Transition};

use crate::runtime::{PlanItemEvent, PlanItemKindClass, PlanItemState};

/// The eight plan item states in spec order (CMMN 1.1 Table 8.4); both
/// machines draw their state nodes from this set.
const ALL_PLAN_ITEM_STATES: &[PlanItemState] = &[
    PlanItemState::Available,
    PlanItemState::Enabled,
    PlanItemState::Disabled,
    PlanItemState::Active,
    PlanItemState::Suspended,
    PlanItemState::Failed,
    PlanItemState::Completed,
    PlanItemState::Terminated,
];

/// The four states of the EventListener/Milestone lifecycle (Table 8.11).
const MILESTONE_LISTENER_STATES: &[PlanItemState] = &[
    PlanItemState::Available,
    PlanItemState::Suspended,
    PlanItemState::Completed,
    PlanItemState::Terminated,
];

/// The state name a `PlanItemState` projects to. The strings are the serde
/// names of the enum variants, because the persisted `"state"` field must stay
/// byte-identical (`"Available"`, `"Active"`, ...).
fn plan_item_state_name(state: PlanItemState) -> &'static str {
    match state {
        PlanItemState::Available => "Available",
        PlanItemState::Enabled => "Enabled",
        PlanItemState::Disabled => "Disabled",
        PlanItemState::Active => "Active",
        PlanItemState::Suspended => "Suspended",
        PlanItemState::Failed => "Failed",
        PlanItemState::Completed => "Completed",
        PlanItemState::Terminated => "Terminated",
    }
}

/// The transition label a `PlanItemEvent` maps to inside the machines. These
/// names are internal (only the interpreter compares them against the event
/// `{"type": ...}` payloads), but they MUST stay consistent between machine
/// construction and
/// [`PlanItemInstance::transition`](crate::runtime::PlanItemInstance::transition) — both go
/// through this helper.
fn plan_item_event_name(event: PlanItemEvent) -> &'static str {
    match event {
        PlanItemEvent::Enable => "enable",
        PlanItemEvent::Start => "start",
        PlanItemEvent::ManualStart => "manualStart",
        PlanItemEvent::Disable => "disable",
        PlanItemEvent::Reenable => "reenable",
        PlanItemEvent::Suspend => "suspend",
        PlanItemEvent::Resume => "resume",
        PlanItemEvent::Complete => "complete",
        PlanItemEvent::Terminate => "terminate",
        PlanItemEvent::Exit => "exit",
        PlanItemEvent::Fault => "fault",
        PlanItemEvent::Reactivate => "reactivate",
        PlanItemEvent::ParentSuspend => "parentSuspend",
        PlanItemEvent::Occur => "occur",
        // `parentResume` is dynamic (its target is the pre-suspend state,
        // Table 8.9 note 2) and is handled in code by
        // [`crate::runtime::PlanItemInstance::transition`], never placed on a machine. `create`
        // is owned by the constructors and `close` by the case machine, so
        // neither is a plan item transition either.
        PlanItemEvent::ParentResume => "parentResume",
        PlanItemEvent::Create => "create",
        PlanItemEvent::Close => "close",
    }
}

/// The outbound transitions of one Stage/Task state — CMMN 1.1 Table 8.8,
/// with `parentResume` (dynamic target) and `create`/`close` handled
/// elsewhere. Each `(event, target)` entry becomes one unguarded
/// [`Transition`] on the state node.
fn stage_task_transitions(source: PlanItemState) -> &'static [(&'static str, &'static str)] {
    use PlanItemState::*;
    match source {
        Available => &[
            ("enable", "Enabled"),
            ("start", "Active"),
            ("exit", "Terminated"),
            ("parentSuspend", "Suspended"),
        ],
        Enabled => &[
            ("manualStart", "Active"),
            ("disable", "Disabled"),
            ("exit", "Terminated"),
            ("parentSuspend", "Suspended"),
        ],
        Disabled => &[
            ("reenable", "Enabled"),
            ("exit", "Terminated"),
            ("parentSuspend", "Suspended"),
        ],
        Active => &[
            ("suspend", "Suspended"),
            ("complete", "Completed"),
            ("terminate", "Terminated"),
            ("exit", "Terminated"),
            ("fault", "Failed"),
            ("parentSuspend", "Suspended"),
        ],
        Suspended => &[("resume", "Active"), ("exit", "Terminated")],
        Failed => &[("reactivate", "Active"), ("exit", "Terminated")],
        Completed | Terminated => &[],
    }
}

/// The outbound transitions of one EventListener/Milestone state — CMMN 1.1
/// Table 8.11. The `terminate` row merges the spec's `terminate` (`Available`)
/// and `parent terminate` (`{Available, Suspended}`) rows, which share the
/// same input event. Table 8.9 propagates suspension into these items as
/// plain `suspend`, so they have no `parentSuspend` row.
fn milestone_listener_transitions(
    source: PlanItemState,
) -> &'static [(&'static str, &'static str)] {
    use PlanItemState::*;
    match source {
        Available => &[
            ("occur", "Completed"),
            ("suspend", "Suspended"),
            ("terminate", "Terminated"),
        ],
        Suspended => &[("resume", "Available"), ("terminate", "Terminated")],
        Completed | Terminated => &[],
        Enabled | Disabled | Active | Failed => &[],
    }
}

/// Builds a flat machine whose states are `states` (in order), starting at the
/// first one (`Available`), with each state's outbound transitions supplied by
/// `transitions`.
fn build_machine(
    id: &'static str,
    states: &[PlanItemState],
    transitions: fn(PlanItemState) -> &'static [(&'static str, &'static str)],
) -> Machine {
    let state_nodes = states
        .iter()
        .map(|state| atomic_node(plan_item_state_name(*state), transitions(*state)))
        .collect();
    Machine {
        id: id.to_owned(),
        initial: plan_item_state_name(states[0]).to_owned(),
        context: ContextSchema { fields: Vec::new() },
        states: state_nodes,
        setup: None,
    }
}

/// One atomic leaf state node with the given unguarded `(event, target)`
/// transitions.
fn atomic_node(name: &str, transitions: &[(&'static str, &'static str)]) -> StateNode {
    let transitions = transitions
        .iter()
        .map(|(event, target)| Transition {
            event: (*event).to_owned(),
            target: Some((*target).to_owned()),
            guard: None,
            actions: Vec::new(),
            description: None,
            delay_ms: None,
            targets: Vec::new(),
        })
        .collect();
    StateNode {
        name: name.to_owned(),
        description: None,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions,
        children: Vec::new(),
        node_type: StateType::Atomic,
        tags: Vec::new(),
        invoke: None,
        on_done: Vec::new(),
        output: None,
    }
}

static STAGE_TASK_MACHINE: OnceLock<Machine> = OnceLock::new();
static MILESTONE_LISTENER_MACHINE: OnceLock<Machine> = OnceLock::new();

/// The Stage/Task lifecycle machine (Table 8.8), built once.
///
/// Returns a reference to the cached machine; `PlanItemInstance::transition`
/// clones it into a fresh [`restingstate_core::Interpreter`] per call (the
/// interpreter keeps interior-mutable per-instance bookkeeping behind
/// `RefCell`s, so it is not `Sync` and not cloneable — a fresh one per call
/// keeps each transition pure, and the machine itself is tiny).
pub(crate) fn stage_task_machine() -> &'static Machine {
    STAGE_TASK_MACHINE
        .get_or_init(|| build_machine("stageTask", ALL_PLAN_ITEM_STATES, stage_task_transitions))
}

/// The EventListener/Milestone lifecycle machine (Table 8.11), built once.
pub(crate) fn milestone_listener_machine() -> &'static Machine {
    MILESTONE_LISTENER_MACHINE.get_or_init(|| {
        build_machine(
            "milestoneListener",
            MILESTONE_LISTENER_STATES,
            milestone_listener_transitions,
        )
    })
}

/// The lifecycle machine of a plan item class.
pub(crate) fn machine_for(class: PlanItemKindClass) -> &'static Machine {
    match class {
        PlanItemKindClass::StageTask => stage_task_machine(),
        PlanItemKindClass::MilestoneListener => milestone_listener_machine(),
    }
}

/// Projects a [`PlanItemState`] onto its machine [`StateValue`] — the atomic
/// value named after the variant. Injective: `value_to_cmmn_state` inverts it
/// for the eight known names.
pub(crate) fn cmmn_state_to_value(state: PlanItemState) -> StateValue {
    StateValue::Atomic(plan_item_state_name(state).to_owned())
}

/// Projects a machine [`StateValue`] back onto a [`PlanItemState`].
///
/// `None` for values the plan item lifecycles never produce: `Compound` and
/// `Parallel` (plan item machines are flat), and atomic values not naming one
/// of the eight states. Such a value would indicate a corrupted persisted
/// instance or a machine-definition bug, never a live transition.
pub(crate) fn value_to_cmmn_state(value: &StateValue) -> Option<PlanItemState> {
    let StateValue::Atomic(name) = value else {
        return None;
    };
    Some(match name.as_str() {
        "Available" => PlanItemState::Available,
        "Enabled" => PlanItemState::Enabled,
        "Disabled" => PlanItemState::Disabled,
        "Active" => PlanItemState::Active,
        "Suspended" => PlanItemState::Suspended,
        "Failed" => PlanItemState::Failed,
        "Completed" => PlanItemState::Completed,
        "Terminated" => PlanItemState::Terminated,
        _ => return None,
    })
}

/// The event payload sent to a machine for a plan item event.
pub(crate) fn event_payload(event: PlanItemEvent) -> serde_json::Value {
    serde_json::json!({ "type": plan_item_event_name(event) })
}

/// Deserializes the `state` field of a plan item instance, rejecting any
/// [`StateValue`] the lifecycles never produce.
///
/// The old derived `Deserialize` on the `PlanItemState` enum rejected unknown
/// variant names at load time; keeping that strictness means a corrupted
/// persisted snapshot fails to load instead of silently projecting to
/// `Available`. Only atomic values naming one of the eight states are
/// accepted.
pub(crate) fn deserialize_plan_item_state<'de, D>(deserializer: D) -> Result<StateValue, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;
    let value = StateValue::deserialize(deserializer)?;
    if value_to_cmmn_state(&value).is_none() {
        return Err(D::Error::custom(format!(
            "unknown plan item state value: {value:?}"
        )));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use restingstate_core::Interpreter;

    /// Every machine target/initial names one of the canonical states and the
    /// machines pass the restingstate structural validation.
    #[test]
    fn machines_are_well_formed_and_only_reference_known_states() {
        for machine in [stage_task_machine(), milestone_listener_machine()] {
            Interpreter::validate_machine(machine).unwrap();
            for state in &machine.states {
                assert_eq!(state.node_type, StateType::Atomic);
                assert!(state.children.is_empty());
                assert!(state.entry.is_empty() && state.exit.is_empty());
                for transition in &state.transitions {
                    assert!(transition.guard.is_none());
                    assert!(transition.delay_ms.is_none());
                    assert!(transition.actions.is_empty());
                    let Some(target) = &transition.target else {
                        panic!("transition without a target on {}", state.name);
                    };
                    assert!(
                        value_to_cmmn_state(&StateValue::Atomic(target.clone())).is_some(),
                        "machine {} targets unknown state {target}",
                        machine.id
                    );
                }
            }
        }
    }

    #[test]
    fn state_value_serializes_like_the_old_plan_item_state_field() {
        assert_eq!(
            serde_json::to_string(&cmmn_state_to_value(PlanItemState::Available)).unwrap(),
            "\"Available\""
        );
        assert_eq!(
            serde_json::to_string(&cmmn_state_to_value(PlanItemState::Active)).unwrap(),
            "\"Active\""
        );
    }

    #[test]
    fn conversions_round_trip() {
        for state in ALL_PLAN_ITEM_STATES {
            let value = cmmn_state_to_value(*state);
            assert_eq!(value_to_cmmn_state(&value), Some(*state));
        }
        for name in ["Closed", "green", ""] {
            assert_eq!(
                value_to_cmmn_state(&StateValue::Atomic(name.to_owned())),
                None
            );
        }
        assert_eq!(
            value_to_cmmn_state(&StateValue::Compound {
                state: "a".to_owned(),
                child: Box::new(StateValue::Atomic("Available".to_owned())),
            }),
            None
        );
    }
}
