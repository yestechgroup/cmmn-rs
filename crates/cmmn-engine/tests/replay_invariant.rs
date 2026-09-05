//! Replay-invariant property tests (deterministic, no external deps).
//!
//! The tests pin the engine's core design claim — that a `CaseEngine` is
//! stateless w.r.t. instances and that every decision is derivable from
//! definition + `case.history()` + case file (DESIGN.md "Engine design
//! invariant"):
//!
//! 1. **Id determinism + engine statelessness.** Two `CaseEngine`s built from
//!    the same definition, driven by fresh [`SequentialAllocator`]s through
//!    the *same* random action walk, must stay fully equal after every step
//!    — plan items, case file, history, timestamps, and the serialized JSON
//!    snapshot, byte for byte. The engine mints instance ids through the
//!    injected allocator (case start, repetition successors, planned
//!    occurrences); nothing else may differ between two runs, or this test
//!    fails on the first divergent step.
//! 2. **Reload equivalence (persistence round-trip per apply).** A control
//!    case lives entirely in memory; a twin is re-serialized and
//!    re-deserialized (the repository snapshot round-trip) *after every
//!    apply* and then continues from the reloaded copy. Both sides must
//!    return identical outcomes and states at every step: loading a
//!    persisted case and continuing must match an in-memory control not
//!    just once at the end, but at *every* checkpoint. A third test runs the
//!    same walk through `CaseService` + a repository (load → apply → save →
//!    notify), where a failed apply persists nothing and the local control
//!    restarts from the durable state — exactly what a caller retrying from
//!    a fresh load does.
//! 3. **The walks are not vacuous.** A coverage probe asserts the random
//!    walks actually reach the id-minting paths (repetition successors and
//!    the prologue's discretionary `Plan`), fire sentries, start plan items,
//!    and elapse the 1-minute timer listener.
//!
//! All of this holds exactly because sentry accumulation/consumption is
//! replayed from the history at the start of every apply rather than kept as
//! engine state. Note the honest limit of what is testable here: plan item
//! *states* and case file *content* are stored on the `CaseInstance` (the
//! unit of persistence), and only the sentry bookkeeping is derived by
//! replaying history — so the meaningful replay statement is the
//! snapshot/restore equivalence exercised below, not a pure
//! rebuild-state-from-history replayer (the domain events merge paired
//! standard events like `start`/`manualStart`, which no public core API can
//! invert).
//!
//! The walk is a bounded pseudo-random action sequence from a seeded LCG
//! (fixed seeds ⇒ fully reproducible; `proptest` deliberately not pulled in
//! — the deterministic harness keeps the suite dependency-free and fast).
//! The trust-onboarding scenario starts with a scripted prologue that drives
//! the case into its deep path (risk assessment active, the discretionary
//! legal review planned) before the randomized steps take over. Random
//! actions mix *mostly legal* moves (weighted by the instance state so the
//! walk makes progress) with deliberately illegal ones (unknown instances,
//! wrong-state transitions, unarmed/premature timer fires, case-file
//! misuse), so error-path consistency is exercised too: an `Err` outcome and
//! the state it leaves behind must agree on both sides. The walk covers the
//! full feature surface: entry/exit sentries with FEEL if-parts and
//! case-file on-parts, manual activation, repetition successors (an
//! id-minting path inside `apply`), nested stages, milestones, user and
//! timer listeners, discretionary planning (another id-minting path), case
//! suspend/resume, completion requests, and case file create/update/
//! replace/delete. Random case-level `terminate` is deliberately not sampled
//! (a terminated case ends the productive part of the walk; the terminate
//! cascade is covered deterministically by the engine's unit/E2E tests).

#![allow(clippy::unwrap_used, clippy::expect_used)]

use chrono::{DateTime, TimeZone, Utc};
use cmmn_core::definition::{EventListenerDefinition, PlanItemKind};
use cmmn_core::event::CaseEvent;
use cmmn_core::ids::{CaseId, PlanItemInstanceId, SequentialAllocator};
use cmmn_core::runtime::{
    CaseFileItemState, CaseInstance, CaseState, PlanItemInstance, PlanItemState,
};
use cmmn_engine::{CaseAction, CaseEngine, PlanningOption};
use serde_json::{Value, json};

const STEPS: usize = 60;
const SEEDS: &[u64] = &[1, 2, 3, 4, 5, 6, 7, 8];

const FIXTURE: &str = include_str!("../../cmmn-json/fixtures/trust-onboarding.case.json");

/// A synthetic definition exercising repetition (bounded by a FEEL
/// `count(rounds) < 4` rule over a case file array), a nested stage with a
/// completion-driven milestone, a FEEL if-part sentry over case file
/// updates, a User listener driving an exit criterion, and a 1-minute Timer
/// listener that the minute-stepping walk actually fires.
const REPEATER: &str = r#"{
  "id": "repeater_v1",
  "name": "Repeater",
  "case_file_model": {
    "items": {
      "rounds": { "id": "rounds", "name": "Rounds", "multiplicity": "ZeroOrOne", "children": [], "properties": [] },
      "data": { "id": "data", "name": "Data", "multiplicity": "ZeroOrOne", "children": [], "properties": [] }
    },
    "children": ["rounds", "data"]
  },
  "plan_model": {
    "id": "root",
    "name": "Root",
    "plan_items": {
      "root": { "id": "root", "name": "Root", "kind": { "Stage": { "children": ["rep", "stage_s", "task_feel", "milestone_m", "user_l", "timer_t"], "auto_complete": false } }, "entry_criteria": [], "exit_criteria": [], "control": null },
      "rep": { "id": "rep", "name": "Rep", "kind": { "Task": { "task_type": "User", "required_role": null, "planning_mode": "None" } }, "entry_criteria": [], "exit_criteria": [], "control": { "manual_activation_rule": null, "required_rule": null, "repetition_rule": { "condition": { "language": "Feel", "source": "count(rounds) < 4" } } } },
      "stage_s": { "id": "stage_s", "name": "S", "kind": { "Stage": { "children": ["task_c"], "auto_complete": false } }, "entry_criteria": [], "exit_criteria": [], "control": null },
      "task_c": { "id": "task_c", "name": "C", "kind": { "Task": { "task_type": "User", "required_role": null, "planning_mode": "None" } }, "entry_criteria": [], "exit_criteria": [{ "id": "crit_exit_c", "sentry_ref": "sentry_leave" }], "control": null },
      "task_feel": { "id": "task_feel", "name": "Feel", "kind": { "Task": { "task_type": "User", "required_role": null, "planning_mode": "None" } }, "entry_criteria": [{ "id": "crit_feel", "sentry_ref": "sentry_amt" }], "exit_criteria": [], "control": null },
      "milestone_m": { "id": "milestone_m", "name": "M", "kind": { "Milestone": {} }, "entry_criteria": [{ "id": "crit_m", "sentry_ref": "sentry_done" }], "exit_criteria": [], "control": null },
      "user_l": { "id": "user_l", "name": "L", "kind": { "EventListener": "User" }, "entry_criteria": [], "exit_criteria": [], "control": null },
      "timer_t": { "id": "timer_t", "name": "T", "kind": { "EventListener": { "Timer": { "duration_iso": "PT1M" } } }, "entry_criteria": [], "exit_criteria": [], "control": null }
    },
    "sentries": {
      "sentry_done": { "id": "sentry_done", "on_parts": [{ "PlanItem": { "source": "task_c", "event": "Complete" } }, { "PlanItem": { "source": "timer_t", "event": "Occur" } }], "if_part": null },
      "sentry_leave": { "id": "sentry_leave", "on_parts": [{ "PlanItem": { "source": "user_l", "event": "Occur" } }], "if_part": null },
      "sentry_amt": { "id": "sentry_amt", "on_parts": [{ "CaseFileItem": { "source": "data", "transition": "Update" } }], "if_part": { "language": "Feel", "source": "data.amount > 100" } }
    },
    "planning_tables": {},
    "discretionary_items": {},
    "applicability_rules": {},
    "auto_complete": false
  },
  "roles": {}
}"#;

/// Scenario index into [`SCENARIOS`]: the fixture (deep, with discretionary
/// planning) and the synthetic repeater (repetition, timers, if-parts).
const FIXTURE_SCENARIO: usize = 0;
const REPEATER_SCENARIO: usize = 1;

const SCENARIOS: &[(&str, &str)] = &[
    ("trust_onboarding_fixture", FIXTURE),
    ("repeater_definition", REPEATER),
];

// ---------------------------------------------------------------------------
// Seeded LCG (deterministic across platforms; no external dependency)
// ---------------------------------------------------------------------------

/// A minimal linear congruential generator; fixed seeds make every walk
/// fully reproducible.
struct Lcg {
    state: u64,
}

impl Lcg {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next(&mut self) -> u64 {
        self.state = self
            .state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.state >> 33
    }

    /// A uniform index below `bound`.
    fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

/// A weighted pick; higher weight wins more often.
fn weighted<T: Clone>(rng: &mut Lcg, candidates: &[(T, u32)]) -> T {
    let total: u32 = candidates.iter().map(|(_, weight)| weight).sum();
    let mut roll = rng.below(total as usize) as u32;
    for (candidate, weight) in candidates {
        if roll < *weight {
            return candidate.clone();
        }
        roll -= *weight;
    }
    candidates.last().unwrap().0.clone()
}

// ---------------------------------------------------------------------------
// Snapshot helpers
// ---------------------------------------------------------------------------

fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 5, 0, 0, 0).unwrap()
}

fn at_of(minute: u64) -> DateTime<Utc> {
    t0() + chrono::Duration::minutes(minute as i64)
}

fn engine_from(json: &str) -> CaseEngine {
    CaseEngine::new(cmmn_json::deserialize_case_definition(json).unwrap()).unwrap()
}

fn roundtrip(case: &CaseInstance) -> CaseInstance {
    serde_json::from_str(&serde_json::to_string(case).unwrap()).unwrap()
}

/// The strongest equality: full structural equality plus byte-identical
/// serialized snapshots (timestamps included), and the log invariants
/// (contiguous sequences, non-decreasing timestamps).
fn assert_cases_equal(label: &str, control: &CaseInstance, twin: &CaseInstance) {
    assert_eq!(control, twin, "{label}: cases diverged");
    assert_eq!(
        serde_json::to_string(control).unwrap(),
        serde_json::to_string(twin).unwrap(),
        "{label}: serialized snapshots diverged"
    );
    for (case, name) in [(control, "control"), (twin, "twin")] {
        for (index, record) in case.history().iter().enumerate() {
            assert_eq!(
                record.sequence, index as u64,
                "{label}: {name} sequence {index} is not contiguous"
            );
        }
        for pair in case.history().windows(2) {
            assert!(
                pair[0].timestamp <= pair[1].timestamp,
                "{label}: {name} timestamps went backwards"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Scripted fixture prologue: drive the fixture into its deep path so the
// random steps that follow start with risk assessment active and the
// discretionary legal-review item offered for planning.
// ---------------------------------------------------------------------------

fn def_id(name: &str) -> cmmn_core::ids::PlanItemDefinitionId {
    cmmn_core::ids::PlanItemDefinitionId::new(name)
}

fn find_instance(case: &CaseInstance, name: &str) -> PlanItemInstanceId {
    CaseEngine::find_instance(case, &def_id(name)).unwrap()
}

fn item_action(
    case: &CaseInstance,
    name: &str,
    action: fn(PlanItemInstanceId) -> CaseAction,
) -> CaseAction {
    action(find_instance(case, name))
}

/// The scripted actions up to (and including) planning the discretionary
/// legal review into the active `risk_assessment` stage. Returns `None` once
/// the prologue is over (or the case left `Active`).
fn fixture_prologue_action(
    step: usize,
    engine: &CaseEngine,
    case: &CaseInstance,
) -> Option<CaseAction> {
    if case.state() != CaseState::Active {
        return None;
    }
    // Step indices are 0-based into the walk; each is one apply.
    let action = match step {
        0 => CaseAction::Start(find_instance(case, "establish_trust")),
        1 => item_action(case, "collect_trust_deed", CaseAction::Start),
        2 => item_action(case, "collect_trust_deed", CaseAction::Complete),
        3 => CaseAction::CaseFileCreate(
            cmmn_core::ids::CaseFileItemId::new("trust_deed"),
            Some(json!({"deedNumber": "TD-1", "executionDate": "2026-09-05"})),
        ),
        4 => item_action(case, "identify_settlor", CaseAction::Start),
        5 => item_action(case, "identify_settlor", CaseAction::Complete),
        6 => CaseAction::CaseFileCreate(
            cmmn_core::ids::CaseFileItemId::new("trustees"),
            Some(json!([])),
        ),
        7 => CaseAction::CaseFileUpdate(
            cmmn_core::ids::CaseFileItemId::new("trustees"),
            Some(json!([
                { "fullName": "Trustee One", "idNumber": "T-1" },
                { "fullName": "Trustee Two", "idNumber": "T-2" }
            ])),
        ),
        8 => item_action(case, "identify_trustees", CaseAction::Start),
        9 => item_action(case, "identify_trustees", CaseAction::Complete),
        10 => CaseAction::Start(find_instance(case, "verify")),
        11 => item_action(case, "verify_identity", CaseAction::Start),
        12 => item_action(case, "verify_identity", CaseAction::Complete),
        13 => item_action(case, "check_documents", CaseAction::Start),
        14 => item_action(case, "check_documents", CaseAction::Complete),
        15 => CaseAction::Start(find_instance(case, "risk_assessment")),
        16 => {
            // Plan the discretionary legal review into the active risk
            // assessment stage (§8.7) — the deterministic id-minting path
            // through `apply`, exercised in every fixture walk.
            let option = engine.planning_options(case).ok().and_then(|options| {
                options
                    .into_iter()
                    .find(|option| option.item.to_string() == "discretionary_legal_review")
            })?;
            CaseAction::Plan {
                item: option.item.clone(),
                context: option.context.clone(),
            }
        }
        _ => return None,
    };
    Some(action)
}

// ---------------------------------------------------------------------------
// Random action generation (mostly legal, deliberately noisy)
// ---------------------------------------------------------------------------

fn kind_of(kind: &PlanItemKind) -> &'static str {
    match kind {
        PlanItemKind::Stage(_) | PlanItemKind::Task(_) => "stage-task",
        PlanItemKind::Milestone(_) => "milestone",
        PlanItemKind::EventListener(EventListenerDefinition::User) => "user-listener",
        PlanItemKind::EventListener(EventListenerDefinition::Timer { .. }) => "timer-listener",
    }
}

/// Samples a case-level action legal-ish in the current case state.
///
/// Random case-level `terminate` is deliberately not sampled: a terminated
/// case ends the productive part of the walk, and the terminate cascade is
/// covered deterministically by the engine's own unit/E2E tests. The random
/// walk keeps the case alive and drives the (legal/illegal mix of)
/// suspend/resume and completion requests instead.
fn sample_case_action(rng: &mut Lcg, case: &CaseInstance) -> CaseAction {
    match case.state() {
        CaseState::Active => weighted(
            rng,
            &[
                (CaseAction::SuspendCase, 10),
                (CaseAction::CompleteCase, 90),
            ],
        ),
        CaseState::Suspended => weighted(
            rng,
            &[(CaseAction::ResumeCase, 95), (CaseAction::SuspendCase, 5)],
        ),
        // Completed / Terminated / Failed: no legal case-level move — feed
        // illegal ones for error-path consistency.
        _ => weighted(
            rng,
            &[
                (CaseAction::CompleteCase, 40),
                (CaseAction::SuspendCase, 30),
                (CaseAction::ResumeCase, 30),
            ],
        ),
    }
}

/// A JSON payload for the case file item `def_id`; shaped so the FEEL rules
/// of the walk scenarios can sometimes hold (e.g. `data.amount > 100`).
fn payload_for(rng: &mut Lcg, def_id: &str) -> Value {
    match def_id {
        "data" => json!({ "amount": rng.below(250) }),
        "rounds" => json!(["round"]),
        _ => json!({ "value": rng.below(1000), "tag": format!("v{}", rng.below(5)) }),
    }
}

/// Samples a case file write for a random item definition: `create` while
/// uncreated, update/replace/delete while available (occasionally illegal
/// on purpose). `CaseAction` exposes no add/remove-child variants (case
/// file child transitions are core-only for now), so array items are grown
/// by wholesale `update`s.
fn sample_case_file_action(
    rng: &mut Lcg,
    engine: &CaseEngine,
    case: &CaseInstance,
) -> Option<CaseAction> {
    let defs: Vec<&cmmn_core::definition::CaseFileItemDefinition> =
        engine.model().case_file_model.items.values().collect();
    if defs.is_empty() {
        return None;
    }
    let def = defs[rng.below(defs.len())];
    let id = def.id.clone();
    let instance = case.case_file.item(&id);
    match instance.and_then(|item| item.state()) {
        None => {
            // Still in Ø: create with a payload that fits the item's use.
            let value = match instance.and_then(|item| item.value.clone()) {
                Some(previous) => previous,
                None => payload_for(rng, id.as_ref()),
            };
            Some(CaseAction::CaseFileCreate(id, Some(value)))
        }
        Some(CaseFileItemState::Discarded) => None,
        Some(CaseFileItemState::Available) => {
            let value = instance.and_then(|item| item.value.clone());
            let array = value.as_ref().is_some_and(|value| value.is_array());
            let roll = rng.below(100);
            if roll < 45 || (array && roll < 55) {
                let updated = match &value {
                    Some(Value::Array(members)) => {
                        let mut members = members.clone();
                        members.push(payload_for(rng, id.as_ref()));
                        Value::Array(members)
                    }
                    _ => payload_for(rng, id.as_ref()),
                };
                Some(CaseAction::CaseFileUpdate(id, Some(updated)))
            } else if roll < 65 {
                Some(CaseAction::CaseFileReplace(
                    id.clone(),
                    Some(payload_for(rng, id.as_ref())),
                ))
            } else if roll < 75 {
                Some(CaseAction::CaseFileDelete(id))
            } else {
                // Misaimed: update before create or a double create are
                // exercised via a second write of a random kind.
                let actions = [
                    CaseAction::CaseFileCreate(id.clone(), Some(payload_for(rng, id.as_ref()))),
                    CaseAction::CaseFileUpdate(id.clone(), Some(payload_for(rng, id.as_ref()))),
                    CaseAction::CaseFileDelete(id),
                ];
                Some(actions[rng.below(actions.len())].clone())
            }
        }
    }
}

/// Samples a plan item action. The root case plan instance is excluded
/// (its lifecycle is the *case* lifecycle, driven by the case-level
/// actions); picking it would randomly complete/suspend/terminate the whole
/// case. Stage/Task instances get the bulk of the picks so the walk makes
/// progress; milestones/listeners are picked less often.
fn sample_item_action(
    rng: &mut Lcg,
    engine: &CaseEngine,
    case: &CaseInstance,
) -> Option<CaseAction> {
    let all: Vec<&PlanItemInstance> = case
        .plan_items
        .values()
        .filter(|instance| instance.parent.is_some())
        .collect();
    if all.is_empty() {
        return None;
    }
    let is_stage_task = |instance: &&&PlanItemInstance| {
        engine
            .model()
            .plan_model
            .plan_items
            .get(&instance.definition_id)
            .is_some_and(|definition| kind_of(&definition.kind) == "stage-task")
    };
    let workable: Vec<&PlanItemInstance> = all.iter().filter(is_stage_task).copied().collect();
    // Progress-biased picks: most item actions start an `Enabled` instance
    // or complete an `Active` one, so the walk moves instead of hovering;
    // the remaining picks fall through to the state-weighted match over the
    // whole pool (listeners, milestones and dormant tasks included).
    let enabled: Vec<&PlanItemInstance> = workable
        .iter()
        .filter(|instance| instance.state() == PlanItemState::Enabled)
        .copied()
        .collect();
    let active: Vec<&PlanItemInstance> = workable
        .iter()
        .filter(|instance| instance.state() == PlanItemState::Active)
        .copied()
        .collect();
    let roll = rng.below(100);
    let (instance, biased) = if roll < 50 && !enabled.is_empty() {
        (enabled[rng.below(enabled.len())], true)
    } else if roll < 75 && !active.is_empty() {
        (active[rng.below(active.len())], true)
    } else {
        (all[rng.below(all.len())], false)
    };
    let definition = engine
        .model()
        .plan_model
        .plan_items
        .get(&instance.definition_id)?;
    let id = instance.id.clone();
    let action = if biased {
        match instance.state() {
            PlanItemState::Enabled => weighted(
                rng,
                &[
                    (CaseAction::Start(id.clone()), 9),
                    (CaseAction::Disable(id), 1),
                ],
            ),
            PlanItemState::Active => weighted(
                rng,
                &[
                    (CaseAction::Complete(id.clone()), 7),
                    (CaseAction::Suspend(id.clone()), 1),
                    (CaseAction::Terminate(id.clone()), 1),
                    (CaseAction::Fault(id), 1),
                ],
            ),
            _ => return None,
        }
    } else {
        match kind_of(&definition.kind) {
            // Stage/Task states not consumed by the biased picks above.
            "stage-task" => match instance.state() {
                PlanItemState::Available => weighted(
                    rng,
                    &[
                        (CaseAction::Enable(id.clone()), 6),
                        (CaseAction::Start(id), 4),
                    ],
                ),
                PlanItemState::Enabled => CaseAction::Start(id),
                PlanItemState::Active => CaseAction::Complete(id),
                PlanItemState::Suspended => weighted(
                    rng,
                    &[
                        (CaseAction::Resume(id.clone()), 4),
                        (CaseAction::Terminate(id), 1),
                    ],
                ),
                PlanItemState::Disabled => CaseAction::ReEnable(id),
                _ => return None,
            },
            // Milestones/listeners move through `occur`-style events.
            "milestone" => match instance.state() {
                PlanItemState::Available => {
                    if rng.below(4) == 0 {
                        CaseAction::Terminate(id)
                    } else {
                        return None;
                    }
                }
                PlanItemState::Suspended => CaseAction::Resume(id),
                _ => return None,
            },
            "user-listener" => match instance.state() {
                PlanItemState::Available => CaseAction::UserEvent(id),
                PlanItemState::Suspended => CaseAction::Resume(id),
                _ => return None,
            },
            // Timer fires are injected with the caller's clock; the engine
            // validates arming and the deadline, so premature fires become
            // error paths and due fires become real occurrences.
            "timer-listener" => match instance.state() {
                PlanItemState::Available => CaseAction::TimerFired(id),
                PlanItemState::Suspended => CaseAction::Resume(id),
                _ => return None,
            },
            _ => return None,
        }
    };
    Some(action)
}

/// Samples a discretionary planning action for a random currently offered
/// option.
fn sample_plan_action(
    rng: &mut Lcg,
    engine: &CaseEngine,
    case: &CaseInstance,
) -> Option<CaseAction> {
    let options: Vec<PlanningOption> = engine.planning_options(case).ok()?;
    if options.is_empty() {
        return None;
    }
    let option = &options[rng.below(options.len())];
    Some(CaseAction::Plan {
        item: option.item.clone(),
        context: option.context.clone(),
    })
}

/// Samples a deliberately wrong action (ghost instance, action from a
/// wrong state) to exercise error-path consistency between the sides.
fn sample_noise_action(rng: &mut Lcg, case: &CaseInstance) -> CaseAction {
    // The root case plan instance is excluded (its lifecycle is the *case*
    // lifecycle, driven by the case-level actions); targeting it with
    // random item events would terminate or complete the whole case.
    let instances: Vec<&PlanItemInstance> = case
        .plan_items
        .values()
        .filter(|instance| instance.parent.is_some())
        .collect();
    if instances.is_empty() {
        return CaseAction::Start(PlanItemInstanceId::new(format!(
            "ghost-{}",
            rng.below(100_000)
        )));
    }
    let instance = instances[rng.below(instances.len())];
    let id = instance.id.clone();
    let candidates = [
        CaseAction::Start(id.clone()),
        CaseAction::Complete(id.clone()),
        CaseAction::Suspend(id.clone()),
        CaseAction::Terminate(id.clone()),
        CaseAction::UserEvent(id.clone()),
        CaseAction::Disable(id.clone()),
        CaseAction::Fault(id),
    ];
    candidates[rng.below(candidates.len())].clone()
}

/// One pseudo-random action for the current state: ~40% plan item work,
/// ~10% discretionary planning, ~30% case file work, ~10% case-level moves,
/// ~10% deliberately illegal noise.
fn sample_action(
    rng: &mut Lcg,
    engine: &CaseEngine,
    case: &CaseInstance,
    _step: usize,
) -> CaseAction {
    // A suspended case stalls all plan item work: make resuming the bias so
    // the walk spends most steps making progress.
    if case.state() == CaseState::Suspended && rng.below(100) < 60 {
        return CaseAction::ResumeCase;
    }
    let active = case.state() == CaseState::Active;
    let roll = rng.below(100);
    if active
        && roll < 45
        && let Some(action) = sample_item_action(rng, engine, case)
    {
        return action;
    }
    if active
        && roll < 55
        && let Some(action) = sample_plan_action(rng, engine, case)
    {
        return action;
    }
    if roll < 80
        && let Some(action) = sample_case_file_action(rng, engine, case)
    {
        return action;
    }
    if roll < 90 {
        return sample_case_action(rng, case);
    }
    sample_noise_action(rng, case)
}

// ---------------------------------------------------------------------------
// Walks
// ---------------------------------------------------------------------------

/// Applies `action` to both sides at `at` and asserts outcome and state
/// equality plus the log discipline (a successful apply appends exactly the
/// events it returns).
#[allow(clippy::too_many_arguments)]
fn apply_both(
    label: &str,
    engine: &CaseEngine,
    control: &mut CaseInstance,
    control_allocator: &mut SequentialAllocator,
    twin: &mut CaseInstance,
    twin_allocator: &mut SequentialAllocator,
    action: CaseAction,
    at: DateTime<Utc>,
) {
    let pre = control.history().len();
    let outcome_control =
        engine.apply_with_allocator(control, action.clone(), at, control_allocator);
    let outcome_twin = engine.apply_with_allocator(twin, action, at, twin_allocator);
    assert_eq!(
        outcome_control, outcome_twin,
        "{label}: engine outcomes diverged (control vs reloaded)"
    );
    assert_cases_equal(label, control, twin);
    if let Ok(events) = &outcome_control {
        let appended: Vec<CaseEvent> = control.history()[pre..]
            .iter()
            .map(|record| record.event.clone())
            .collect();
        assert_eq!(
            appended, *events,
            "{label}: a successful apply must append exactly the events it returns"
        );
    }
}

/// The action of walk `step`: a scripted prologue action for the fixture
/// (steps 0..15), a random action afterwards.
fn step_action(
    scenario: usize,
    step: usize,
    rng: &mut Lcg,
    engine: &CaseEngine,
    case: &CaseInstance,
) -> CaseAction {
    if scenario == FIXTURE_SCENARIO
        && let Some(action) = fixture_prologue_action(step, engine, case)
    {
        return action;
    }
    sample_action(rng, engine, case, step)
}

fn walk_parallel(scenario_index: usize, seed: u64, steps: usize) {
    let (name, json) = SCENARIOS[scenario_index];
    let label = format!("{name} (seed {seed})");
    let engine_a = engine_from(json);
    let engine_b = engine_from(json);
    let mut allocator_a = SequentialAllocator::default();
    let mut allocator_b = SequentialAllocator::default();
    let case_id = CaseId::new("case");

    let (mut case_a, _) = engine_a
        .start_with_allocator(case_id.clone(), at_of(0), &mut allocator_a)
        .unwrap();
    let (mut case_b, _) = engine_b
        .start_with_allocator(case_id, at_of(0), &mut allocator_b)
        .unwrap();
    assert_cases_equal(&label, &case_a, &case_b);

    let mut rng = Lcg::new(seed);
    for step in 1..=steps {
        let action = step_action(scenario_index, step - 1, &mut rng, &engine_a, &case_a);
        let at = at_of(step as u64);
        let pre = case_a.history().len();
        let outcome_a =
            engine_a.apply_with_allocator(&mut case_a, action.clone(), at, &mut allocator_a);
        let outcome_b = engine_b.apply_with_allocator(&mut case_b, action, at, &mut allocator_b);
        assert_eq!(
            outcome_a, outcome_b,
            "{label}: step {step}: two stateless engines diverged"
        );
        assert_cases_equal(&format!("{label}: step {step}"), &case_a, &case_b);
        if let Ok(events) = &outcome_a {
            let appended: Vec<CaseEvent> = case_a.history()[pre..]
                .iter()
                .map(|record| record.event.clone())
                .collect();
            assert_eq!(
                appended, *events,
                "{label}: step {step}: apply must append exactly the events it returns"
            );
        }
        // Derived engine data must agree too (timer deadlines are a pure
        // function of state + history).
        assert_eq!(
            engine_a.timer_deadlines(&case_a),
            engine_b.timer_deadlines(&case_b),
            "{label}: step {step}: derived timer deadlines diverged"
        );
    }
}

fn walk_reload(scenario_index: usize, seed: u64, steps: usize) {
    let (name, json) = SCENARIOS[scenario_index];
    let label = format!("{name} (seed {seed})");
    let engine = engine_from(json);
    // The control keeps one allocator across the whole walk (its numbering
    // is the run's ground truth). The twin is re-loaded from the control's
    // snapshot after every step; a *continuation* allocator must resume the
    // numbering where the loaded snapshot left off — every id the snapshot
    // contains was allocated once, so a sequential allocator resumes at
    // `plan_items + case file items` of the loaded case. (A fresh allocator
    // would restart at `id-0` and collide with the ids the snapshot already
    // holds.) See `SequentialAllocator` docs.
    let mut control_allocator = SequentialAllocator::default();

    let (mut control, _) = engine
        .start_with_allocator(CaseId::new("case"), at_of(0), &mut control_allocator)
        .unwrap();
    let mut twin = roundtrip(&control);
    assert_cases_equal(&label, &control, &twin);

    let mut rng = Lcg::new(seed);
    for step in 1..=steps {
        let action = step_action(scenario_index, step - 1, &mut rng, &engine, &control);
        let at = at_of(step as u64);
        let twin_issued = (twin.plan_items.len() + twin.case_file.items.len()) as u64;
        let mut twin_allocator = SequentialAllocator::starting_at(twin_issued);
        apply_both(
            &format!("{label}: step {step}"),
            &engine,
            &mut control,
            &mut control_allocator,
            &mut twin,
            &mut twin_allocator,
            action,
            at,
        );
        // "Restart": the persisted snapshot is reloaded before the next
        // apply, exactly like a repository round-trip between operations.
        twin = roundtrip(&control);
        assert_cases_equal(&label, &control, &twin);
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn sequential_allocators_reproduce_byte_identical_runs_on_two_engines() {
    // Determinism + statelessness: two engines from the same definition,
    // fed fresh sequential allocators and identical action walks, must stay
    // byte-identical after every step (see module docs).
    for scenario in [FIXTURE_SCENARIO, REPEATER_SCENARIO] {
        for seed in SEEDS {
            walk_parallel(scenario, *seed, STEPS);
        }
    }
}

#[test]
fn reloading_after_every_apply_matches_the_in_memory_control() {
    // Persistence round-trip consistency: continuing a case from its
    // serialized snapshot after *every* apply must match the in-memory
    // control at every checkpoint (see module docs).
    for scenario in [FIXTURE_SCENARIO, REPEATER_SCENARIO] {
        for seed in SEEDS {
            walk_reload(scenario, *seed, STEPS);
        }
    }
}

// ---------------------------------------------------------------------------
// Coverage probe (kept as a test: the random walks must actually reach the
// id-minting and sentry machinery, or the determinism tests would be
// vacuous).
// ---------------------------------------------------------------------------

#[test]
fn the_walks_reach_id_minting_and_sentry_paths() {
    let (mut created, mut planned, mut satisfied, mut started, mut timer_fires) =
        (0usize, 0usize, 0usize, 0usize, 0usize);
    for (scenario_index, seed) in [
        (FIXTURE_SCENARIO, 1),
        (REPEATER_SCENARIO, 1),
        (REPEATER_SCENARIO, 2),
        (REPEATER_SCENARIO, 3),
        (REPEATER_SCENARIO, 4),
        (REPEATER_SCENARIO, 5),
    ] {
        let (_, json) = SCENARIOS[scenario_index];
        let engine = engine_from(json);
        let mut allocator = SequentialAllocator::default();
        let (mut case, _) = engine
            .start_with_allocator(CaseId::new("case"), at_of(0), &mut allocator)
            .unwrap();
        let mut rng = Lcg::new(seed);
        for step in 1..=STEPS {
            let action = step_action(scenario_index, step - 1, &mut rng, &engine, &case);
            let at = at_of(step as u64);
            let outcomes = engine.apply_with_allocator(&mut case, action, at, &mut allocator);
            for event in outcomes.unwrap_or_default() {
                match event {
                    CaseEvent::PlanItemCreated { .. } => created += 1,
                    CaseEvent::DiscretionaryItemPlanned { .. } => planned += 1,
                    CaseEvent::SentrySatisfied { .. } => satisfied += 1,
                    CaseEvent::PlanItemStarted { .. } => started += 1,
                    CaseEvent::PlanItemOccurred { definition, .. }
                        if definition.to_string() == "timer_t" =>
                    {
                        timer_fires += 1
                    }
                    _ => {}
                }
            }
        }
    }
    // The fixture seed 1 run reaches the prologue `Plan` at least once; the
    // repeater runs (seeds 1..5) mint repetition successors repeatedly.
    // The fixture seed 1 run reaches the prologue `Plan` at least once; the
    // repeater runs (seeds 1..5) mint repetition successors repeatedly.
    assert!(
        created >= 6,
        "repetition successors must be minted: {created}"
    );
    assert!(
        planned >= 1,
        "discretionary planning must be reached: {planned}"
    );
    assert!(satisfied >= 8, "sentries must fire: {satisfied}");
    assert!(started >= 30, "plan items must start: {started}");
    assert!(timer_fires >= 2, "timers must elapse: {timer_fires}");
}

/// The reload walk through `CaseService` + a minimal in-memory repository:
/// every operation is a real load → apply → save cycle, and the *durable*
/// state is compared with a local control after every step.
///
/// Failure semantics of the comparison: a successful `apply_case` persists
/// the applied state, so the control must equal the stored snapshot; a
/// failed `apply_case` (an engine error mid-apply can already have mutated
/// the loaded copy — the engine is not transactional around evaluation
/// errors) persists *nothing*, so the durable state is unchanged and the
/// control is rebuilt from the repository — exactly what a real caller
/// retrying from a fresh load does. The local minting allocator restarts at
/// the persisted counter each step, so ids minted by a failed apply (which
/// never reach the repository) cannot desynchronize later successes.
#[test]
fn service_roundtrips_after_every_apply_match_an_in_memory_control() {
    use std::sync::Arc;

    use cmmn_engine::{CaseRepository, CaseService, RepoError, ServiceError};

    #[derive(Debug, Default)]
    struct MemRepository {
        row: std::sync::Mutex<Option<MemRow>>,
    }
    #[derive(Debug, Clone)]
    struct MemRow {
        sequence: u64,
        body: String,
    }
    impl CaseRepository for MemRepository {
        fn load(&self, case_id: &CaseId) -> Result<Option<CaseInstance>, RepoError> {
            let row = self.row.lock().unwrap();
            let Some(row) = row.as_ref() else {
                return Ok(None);
            };
            let case: CaseInstance =
                serde_json::from_str(&row.body).map_err(|error| RepoError::Deserialize {
                    case_id: case_id.to_string(),
                    message: error.to_string(),
                })?;
            if case.id != *case_id {
                return Err(RepoError::Corrupt {
                    case_id: case_id.to_string(),
                    message: "id mismatch".to_owned(),
                });
            }
            if case.history().len() as u64 != row.sequence {
                return Err(RepoError::Corrupt {
                    case_id: case_id.to_string(),
                    message: "sequence mismatch".to_owned(),
                });
            }
            Ok(Some(case))
        }
        fn save(
            &self,
            case: &CaseInstance,
            expected_sequence: Option<u64>,
        ) -> Result<(), RepoError> {
            let mut slot = self.row.lock().unwrap();
            let stored = slot.as_ref().map(|row| row.sequence);
            match (expected_sequence, stored) {
                (None, Some(_)) => Err(RepoError::AlreadyExists {
                    case_id: case.id.to_string(),
                }),
                (Some(_), None) => Err(RepoError::NotFound {
                    case_id: case.id.to_string(),
                }),
                (Some(expected), Some(actual)) if expected != actual => Err(RepoError::Conflict {
                    case_id: case.id.to_string(),
                    expected: Some(expected),
                    actual: Some(actual),
                }),
                _ => {
                    let body = serde_json::to_string(case).unwrap();
                    *slot = Some(MemRow {
                        sequence: case.history().len() as u64,
                        body,
                    });
                    Ok(())
                }
            }
        }
        fn delete(&self, case_id: &CaseId) -> Result<bool, RepoError> {
            let mut slot = self.row.lock().unwrap();
            let present = slot.is_some();
            let matches = slot
                .as_ref()
                .is_some_and(|row| row.body.contains(&format!("\"id\":\"{case_id}\"")));
            if present && matches {
                *slot = None;
            }
            Ok(present && matches)
        }
        fn list(&self) -> Result<Vec<CaseId>, RepoError> {
            Ok(self
                .row
                .lock()
                .unwrap()
                .as_ref()
                .map(|_| vec![CaseId::new("case")])
                .unwrap_or_default())
        }
    }

    for scenario in [FIXTURE_SCENARIO, REPEATER_SCENARIO] {
        for &seed in SEEDS {
            let (name, json) = SCENARIOS[scenario];
            let label = format!("{name} (seed {seed})");
            let engine = engine_from(json);
            let case_id = CaseId::new("case");
            let repository = Arc::new(MemRepository::default());
            let service = CaseService::new(engine_from(json), repository.clone());
            // The durable allocator counter: ids minted by persisted
            // operations (the case start and every successful apply).
            let mut persisted_allocator = SequentialAllocator::default();
            let start = service
                .start_case_with_allocator(case_id.clone(), at_of(0), &mut persisted_allocator)
                .unwrap();
            assert_cases_equal(
                &label,
                &start.case,
                &repository.load(&case_id).unwrap().unwrap(),
            );

            let mut rng = Lcg::new(seed);
            for step in 1..=STEPS {
                // The local control starts every step from the durable state
                // (a real caller loads before applying)...
                let mut control = repository.load(&case_id).unwrap().unwrap();
                // ...and mints with an allocator continuing the persisted
                // counter, so a failed (unpersisted) apply cannot move the
                // numbering out of step.
                let mut control_allocator =
                    SequentialAllocator::starting_at(persisted_allocator.issued());
                let action = step_action(scenario, step - 1, &mut rng, &engine, &control);
                let at = at_of(step as u64);
                let pre = control.history().len() as u64;

                match service.apply_case_with_allocator(
                    &case_id,
                    action.clone(),
                    at,
                    &mut persisted_allocator,
                ) {
                    Ok(update) => {
                        let outcome = engine
                            .apply_with_allocator(&mut control, action, at, &mut control_allocator)
                            .unwrap_or_else(|error| {
                                panic!("{label}: step {step}: control failed ({error:?}) but the service apply succeeded")
                            });
                        let stored_events: Vec<CaseEvent> = update
                            .events
                            .iter()
                            .map(|record| record.event.clone())
                            .collect();
                        assert_eq!(
                            outcome, stored_events,
                            "{label}: step {step}: stored records diverge from the local outcome"
                        );
                        assert_eq!(
                            control.history().len() as u64,
                            pre + update.events.len() as u64,
                            "{label}: step {step}: the service appended a different number of records"
                        );
                        assert_cases_equal(
                            &format!("{label}: step {step}"),
                            &control,
                            &update.case,
                        );
                        let reloaded = repository.load(&case_id).unwrap().unwrap();
                        assert_cases_equal(&label, &control, &reloaded);
                        assert_eq!(
                            engine.timer_deadlines(&control),
                            engine.timer_deadlines(&reloaded),
                            "{label}: step {step}: derived deadlines diverged after persistence"
                        );
                    }
                    Err(ServiceError::Engine(error)) => {
                        // Nothing was persisted: the equivalent local run
                        // fails on the same durable state with the same
                        // error; its partial mutations are discarded by the
                        // fresh load at the next step (documented above).
                        let outcome = engine
                            .apply_with_allocator(&mut control, action, at, &mut control_allocator)
                            .unwrap_err();
                        assert_eq!(
                            outcome, error,
                            "{label}: step {step}: error outcomes diverged"
                        );
                        assert_cases_equal(
                            &label,
                            &repository.load(&case_id).unwrap().unwrap(),
                            &service.load(&case_id).unwrap().unwrap(),
                        );
                    }
                    Err(other) => {
                        panic!("{label}: step {step}: unexpected service failure: {other:?}")
                    }
                }
            }
        }
    }
}
