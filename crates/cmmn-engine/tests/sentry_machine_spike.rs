//! PROTOTYPE SPIKE — restingstate fallible guards for CMMN sentry firing
//! decisions (deferred Wave 2; DESIGN.md "Restingstate integration").
//!
//! NOTHING here is wired into the engine. The purpose is to answer, with
//! tiny passing tests as evidence, whether a restingstate machine whose
//! firing transition carries a *fallible* guard named `sentry:<id>` is a
//! sound encoding of "a CMMN sentry fires when all on-parts are seen AND the
//! if-part holds", or whether the plain `GuardRegistry::evaluate_fallible`
//! call (no per-criterion machine) is the right seam.
//!
//! Questions answered:
//!   Q1 — plain fallible-guard call (fallback candidate): error/false/missing
//!        semantics of `GuardRegistry::evaluate_fallible`.
//!   Q2 — machine with a guard-holding firing transition: encodings (a)
//!        eventless and (b) named-event, fired-vs-false-vs-error
//!        distinguishability, and the spurious-Err question on the no-match
//!        path.
//!   Q3 — on-part accumulation in machine state vs. the narrow engine-side
//!        firing-decision machine.
//!   Q4 — GuardError -> cmmn EngineError::Expression mapping (downcast), and
//!        the Clone/PartialEq constraint on EngineError.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use cmmn_core::expression::{
    Expression, ExpressionError, ExpressionLanguage, feel_scope_from_json,
};
use cmmn_engine::error::EngineError;
use serde_json::{Value, json};
use xstate_core::clock::MockClock;
use xstate_core::guards::{GuardError, GuardImpl, GuardRegistry};
use xstate_core::{ActionRegistry, Interpreter, StateValue};
use xstate_ir::{ContextSchema, Guard, Machine, StateNode, StateType, Transition};

// ---------------------------------------------------------------------------
// Helpers shared by the prototypes
// ---------------------------------------------------------------------------

/// Parses a FEEL expression exactly like `CaseEngine::new` parses if-parts.
fn parse(source: &str) -> Expression {
    Expression::parse(ExpressionLanguage::Feel, source).unwrap()
}

/// A fallible guard named `name` that evaluates `expression` (a CMMN sentry
/// if-part) against the case-file JSON handed to it as the restingstate
/// `context`. A FEEL error is boxed and returned as `Err`, so the interpreter
/// / registry can propagate it as a `GuardError` — never as a FALSE gate.
fn if_part_guard(name: &str, expression: Expression) -> GuardImpl {
    GuardImpl::new_fallible(name.to_owned(), move |context, _event| {
        let scope = feel_scope_from_json(context).map_err(|err| {
            Box::new(ExpressionError::DataConversion {
                message: err.to_string(),
            }) as Box<dyn std::error::Error + Send + Sync>
        })?;
        expression
            .evaluate_bool(&scope)
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
    })
}

/// The one send the prototypes need: a fresh interpreter (exactly like
/// `PlanItemInstance::transition` and the Wave-2 design would use), a
/// caller-held `StateValue`, and the caller's context JSON.
fn poke(
    machine: &Machine,
    state: &StateValue,
    event_type: &str,
    context: &mut Value,
    guards: &GuardRegistry,
) -> Result<Option<StateValue>, GuardError> {
    let interpreter = Interpreter::new(machine.clone());
    let actions = ActionRegistry::new();
    interpreter.send_with_registry_fallible(
        state,
        &json!({ "type": event_type }),
        context,
        guards,
        &actions,
        &MockClock::new(0),
    )
}

/// A two-atomic-state decision machine: `ready` --`event`/`sentry:<id>`--> `fired`.
/// `event` is `""` for encoding (a), or a named type for encoding (b).
fn firing_machine(event: &str) -> Machine {
    let ready = StateNode {
        name: "ready".into(),
        description: None,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions: vec![Transition {
            event: event.to_owned(),
            target: Some("fired".into()),
            guard: Some(Guard {
                name: "sentry:s".into(),
            }),
            actions: Vec::new(),
            description: None,
            delay_ms: None,
            targets: Vec::new(),
        }],
        children: Vec::new(),
        node_type: StateType::Atomic,
        tags: Vec::new(),
        invoke: None,
        on_done: Vec::new(),
        output: None,
    };
    let fired = atomic("fired");
    Machine {
        id: "sentryFire".into(),
        initial: "ready".into(),
        context: ContextSchema { fields: Vec::new() },
        states: vec![ready, fired],
        setup: None,
    }
}

fn atomic(name: &str) -> StateNode {
    StateNode {
        name: name.into(),
        description: None,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions: Vec::new(),
        children: Vec::new(),
        node_type: StateType::Atomic,
        tags: Vec::new(),
        invoke: None,
        on_done: Vec::new(),
        output: None,
    }
}

/// Q4 mapping: recover the original FEEL error from a `GuardError` and wrap
/// it as the engine's `EngineError::Expression`. `GuardError` is Debug-only
/// (not Clone/PartialEq), so `EngineError` must NOT store it — the source is
/// downcast to the Clone+PartialEq `ExpressionError` and cloned out.
fn map_guard_error(error: &GuardError) -> EngineError {
    if let Some(expression_error) = error.source.downcast_ref::<ExpressionError>() {
        EngineError::Expression(expression_error.clone())
    } else {
        EngineError::Expression(ExpressionError::Evaluation {
            expression: error.guard_name.clone(),
            message: error.to_string(),
        })
    }
}

// Static proof for Q4: ExpressionError is 'static + Send + Sync, so it can be
// boxed into the fallible-guard contract
// (`Box<dyn Error + Send + Sync>`) and downcast back out of a GuardError.
#[allow(dead_code)]
fn assert_expression_error_is_static_send_sync() {
    fn require<T: std::error::Error + Send + Sync + 'static>() {}
    require::<ExpressionError>();
    require::<cmmn_core::expression::ScopeError>();
}

// ---------------------------------------------------------------------------
// Q1 — the plain fallible-guard call (fallback candidate)
// ---------------------------------------------------------------------------

#[test]
fn q1_fallible_guard_true_false_and_missing() {
    let mut registry = GuardRegistry::new();
    registry.register(if_part_guard("sentry:s", parse("data.amount > 100")));
    let event = json!({ "type": "" });

    // Ok(true) when the if-part holds.
    let ctx = json!({ "data": { "amount": 200 } });
    assert!(
        registry
            .evaluate_fallible("sentry:s", &ctx, &event)
            .unwrap()
    );

    // Ok(false) — a boolean FALSE, distinguishable from an error (b).
    let ctx = json!({ "data": { "amount": 50 } });
    assert!(
        !registry
            .evaluate_fallible("sentry:s", &ctx, &event)
            .unwrap()
    );

    // Missing guard name defaults to Ok(true) — the documented restingstate
    // behavior. The engine must therefore register an if-part guard for every
    // if-part-bearing sentry, or the sentry silently fires unconditionally.
    assert!(
        registry
            .evaluate_fallible("no-such-guard", &ctx, &event)
            .unwrap()
    );
}

#[test]
fn q1_feel_error_propagates_as_guard_error_not_false() {
    let mut registry = GuardRegistry::new();
    let expression = parse("data.score > 5");
    registry.register(if_part_guard("sentry:s", expression.clone()));
    let ctx = json!({ "data": { "note": "y" } });
    let event = json!({ "type": "" });

    let result = registry.evaluate_fallible("sentry:s", &ctx, &event);
    assert!(
        result.is_err(),
        "a FEEL error must not collapse into a FALSE gate"
    );
    let error = result.unwrap_err();
    assert_eq!(error.guard_name, "sentry:s");

    // The recovered ExpressionError is exactly the one the engine's current
    // direct path (`evaluate_expression`) would produce for the same data.
    let scope = feel_scope_from_json(&ctx).unwrap();
    let direct = expression.evaluate_bool(&scope).unwrap_err();
    let recovered = error.source.downcast_ref::<ExpressionError>().unwrap();
    assert_eq!(
        recovered, &direct,
        "downcast must recover the original error"
    );
}

// ---------------------------------------------------------------------------
// Q2 — machine with a guard-holding firing transition
// ---------------------------------------------------------------------------

#[test]
fn q2_encoding_b_named_event_fires_stays_and_errors_are_distinguishable() {
    let machine = firing_machine("check");
    Interpreter::validate_machine(&machine).unwrap();
    let mut registry = GuardRegistry::new();

    // Ok(true): the transition fires — the caller sees Some(StateValue "fired").
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| Ok(true)));
    let mut context = json!({});
    let next = poke(
        &machine,
        &StateValue::Atomic("ready".into()),
        "check",
        &mut context,
        &registry,
    )
    .unwrap();
    assert_eq!(next, Some(StateValue::Atomic("fired".into())));

    // Ok(false): guard FALSE means the transition does not fire — the machine
    // stays `ready` (Ok(None)), so a later pass can re-try (§8.2.1: a FALSE
    // if-part persists accumulation).
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| Ok(false)));
    let next = poke(
        &machine,
        &StateValue::Atomic("ready".into()),
        "check",
        &mut context,
        &registry,
    )
    .unwrap();
    assert_eq!(next, None);

    // Err: the guard error propagates as Err(GuardError) — the caller aborts
    // UNCONSUMED, exactly like the pinned engine test requires.
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| {
        Err("FEEL boom".into())
    }));
    assert!(
        poke(
            &machine,
            &StateValue::Atomic("ready".into()),
            "check",
            &mut context,
            &registry
        )
        .is_err()
    );
}

#[test]
fn q2_encoding_a_eventless_transition_is_a_direct_poke_not_an_auto_fire() {
    // Encoding (a): the firing transition is eventless (`event: ""`).
    let machine = firing_machine("");
    let mut registry = GuardRegistry::new();
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| Ok(true)));

    // Firing an eventless edge still requires an explicit poke with an empty
    // event type: resolve_always only runs *after* a real transition matched,
    // so on the initial state an eventless edge never fires by itself.
    let mut context = json!({});
    let next = poke(
        &machine,
        &StateValue::Atomic("ready".into()),
        "",
        &mut context,
        &registry,
    )
    .unwrap();
    assert_eq!(next, Some(StateValue::Atomic("fired".into())));

    // Guard FALSE on the eventless edge: stays ready.
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| Ok(false)));
    assert_eq!(
        poke(
            &machine,
            &StateValue::Atomic("ready".into()),
            "",
            &mut context,
            &registry
        )
        .unwrap(),
        None
    );

    // Guard error on the eventless edge propagates (fallible).
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| {
        Err("boom".into())
    }));
    assert!(
        poke(
            &machine,
            &StateValue::Atomic("ready".into()),
            "",
            &mut context,
            &registry
        )
        .is_err()
    );
}

#[test]
fn q2_retry_after_false_refires_when_the_context_changes() {
    // The §8.2.1 re-evaluation loop: a FALSE if-part leaves the machine
    // `ready`; the engine re-pokes on later passes and the machine fires once
    // the if-part holds — with NO state to reset in between.
    let machine = firing_machine("check");
    let mut registry = GuardRegistry::new();
    let expression = parse("data.amount > 100");
    registry.register(if_part_guard("sentry:s", expression.clone()));

    let mut context = json!({ "data": { "amount": 50 } });
    let state = StateValue::Atomic("ready".into());
    assert_eq!(
        poke(&machine, &state, "check", &mut context, &registry).unwrap(),
        None,
        "FALSE if-part: criterion stays ready"
    );

    // Same machine state (still `ready`), richer case file.
    context = json!({ "data": { "amount": 200 } });
    assert_eq!(
        poke(&machine, &state, "check", &mut context, &registry).unwrap(),
        Some(StateValue::Atomic("fired".into()))
    );
}

#[test]
fn q2_no_spurious_err_on_the_no_match_path_for_the_flat_decision_machine() {
    // The critical question: send_fallible runs always/after/completion
    // resolution even on the no-match path. For the flat two-state machine
    // (no delayed transitions, no on_done, no compound/final children) there
    // is nothing for those loops to evaluate, so a guard that WOULD error
    // must not be evaluated when the event matches nothing.
    let machine = firing_machine("check");
    let mut registry = GuardRegistry::new();
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| {
        Err("should not be evaluated".into())
    }));

    let mut context = json!({});
    let result = poke(
        &machine,
        &StateValue::Atomic("ready".into()),
        "unrelated-event",
        &mut context,
        &registry,
    );
    assert_eq!(
        result.unwrap(),
        None,
        "no transition matched: Ok(None), not Err"
    );
}

#[test]
fn q2_always_edge_in_a_bigger_machine_re_evaluates_after_any_real_transition() {
    // Restingstate surprise that matters for encoding (a) in a machine with
    // more than one transition: an eventless guard-holding edge is re-resolved
    // by resolve_always after ANY real transition along the same path. If that
    // edge is the if-part gate, it is therefore evaluated as soon as the
    // machine *enters* its state — not only on an explicit "" poke — and a
    // guard error on it aborts even though the triggering transition matched.
    //
    // ready --satisfied--> armed --""/sentry:s--> fired
    let armed = StateNode {
        name: "armed".into(),
        description: None,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions: vec![Transition {
            event: "".into(),
            target: Some("fired".into()),
            guard: Some(Guard {
                name: "sentry:s".into(),
            }),
            actions: Vec::new(),
            description: None,
            delay_ms: None,
            targets: Vec::new(),
        }],
        children: Vec::new(),
        node_type: StateType::Atomic,
        tags: Vec::new(),
        invoke: None,
        on_done: Vec::new(),
        output: None,
    };
    let ready = StateNode {
        name: "ready".into(),
        description: None,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions: vec![Transition {
            event: "satisfied".into(),
            target: Some("armed".into()),
            guard: None,
            actions: Vec::new(),
            description: None,
            delay_ms: None,
            targets: Vec::new(),
        }],
        children: Vec::new(),
        node_type: StateType::Atomic,
        tags: Vec::new(),
        invoke: None,
        on_done: Vec::new(),
        output: None,
    };
    let machine = Machine {
        id: "sentryArmed".into(),
        initial: "ready".into(),
        context: ContextSchema { fields: Vec::new() },
        states: vec![ready, armed, atomic("fired")],
        setup: None,
    };
    let mut context = json!({});
    let state = StateValue::Atomic("ready".into());

    // Guard FALSE on the always edge: `satisfied` moves to `armed`, the always
    // edge is blocked, and the caller can tell "not fired yet" from the state.
    let mut registry = GuardRegistry::new();
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| Ok(false)));
    assert_eq!(
        poke(&machine, &state, "satisfied", &mut context, &registry).unwrap(),
        Some(StateValue::Atomic("armed".into()))
    );

    // Guard error on the always edge: resolve_always propagates it as Err,
    // even though the `satisfied` transition itself matched. The caller must
    // treat this as an aborted (unconsumed) apply.
    let mut registry = GuardRegistry::new();
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| {
        Err("boom".into())
    }));
    let error = poke(&machine, &state, "satisfied", &mut context, &registry).unwrap_err();
    assert_eq!(error.guard_name, "sentry:s");
}

// ---------------------------------------------------------------------------
// Q3 — on-part accumulation in machine state vs. the narrow firing decision
// ---------------------------------------------------------------------------

#[test]
fn q2_eventless_edge_does_not_reresolve_after_settling_in_its_state() {
    // Companion finding for encoding (a): an eventless edge is only resolved
    // in the microstep that follows a real transition. Once the machine has
    // settled in `armed` (guard was FALSE), a later unrelated event does NOT
    // re-evaluate the always edge (resolve_always is not part of the no-match
    // path); the engine must explicitly poke `""` (or re-enter the state) to
    // re-check the if-part. Same machine as the previous test.
    let armed = StateNode {
        name: "armed".into(),
        description: None,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions: vec![Transition {
            event: "".into(),
            target: Some("fired".into()),
            guard: Some(Guard {
                name: "sentry:s".into(),
            }),
            actions: Vec::new(),
            description: None,
            delay_ms: None,
            targets: Vec::new(),
        }],
        children: Vec::new(),
        node_type: StateType::Atomic,
        tags: Vec::new(),
        invoke: None,
        on_done: Vec::new(),
        output: None,
    };
    let ready = StateNode {
        name: "ready".into(),
        description: None,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions: vec![Transition {
            event: "satisfied".into(),
            target: Some("armed".into()),
            guard: None,
            actions: Vec::new(),
            description: None,
            delay_ms: None,
            targets: Vec::new(),
        }],
        children: Vec::new(),
        node_type: StateType::Atomic,
        tags: Vec::new(),
        invoke: None,
        on_done: Vec::new(),
        output: None,
    };
    let machine = Machine {
        id: "sentryArmed".into(),
        initial: "ready".into(),
        context: ContextSchema { fields: Vec::new() },
        states: vec![ready, armed, atomic("fired")],
        setup: None,
    };
    let mut registry = GuardRegistry::new();
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| Ok(false)));
    let mut context = json!({});
    let state = StateValue::Atomic("ready".into());
    let in_armed = poke(&machine, &state, "satisfied", &mut context, &registry)
        .unwrap()
        .unwrap();
    assert_eq!(in_armed, StateValue::Atomic("armed".into()));

    // Guard is still FALSE in the registry, but an unrelated event must neither
    // fire nor error — the always edge is not re-evaluated on the no-match path.
    let mut registry = GuardRegistry::new();
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| {
        Err("would abort if spuriously evaluated".into())
    }));
    assert_eq!(
        poke(
            &machine,
            &in_armed,
            "some.case.file.event",
            &mut context,
            &registry
        )
        .unwrap(),
        None
    );

    // An explicit "" poke re-checks the edge: now TRUE fires it.
    let mut registry = GuardRegistry::new();
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| Ok(true)));
    assert_eq!(
        poke(&machine, &in_armed, "", &mut context, &registry).unwrap(),
        Some(StateValue::Atomic("fired".into()))
    );
}

#[test]
fn q3_accumulation_lives_in_the_caller_threaded_state_value_not_the_guard() {
    // Fold on-part accumulation into a machine: an armed compound that must
    // see `taskA.complete` and then `taskB.complete` before a guarded
    // transition may fire. What the test shows: the machine has NO memory of
    // its own — a fresh interpreter handed the initial `readyA` state cannot
    // know that taskA already completed, so firing depends entirely on the
    // caller threading the returned StateValue back in on the next poke. That
    // caller-held StateValue (plus the mutation-carrying context) is exactly
    // per-criterion machine memory the engine would have to persist; the
    // existing replay-derived RunState already provides it for free.
    let ready_a = StateNode {
        name: "readyA".into(),
        description: None,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions: vec![Transition {
            event: "taskA.complete".into(),
            target: Some("readyB".into()),
            guard: None,
            actions: Vec::new(),
            description: None,
            delay_ms: None,
            targets: Vec::new(),
        }],
        children: Vec::new(),
        node_type: StateType::Atomic,
        tags: Vec::new(),
        invoke: None,
        on_done: Vec::new(),
        output: None,
    };
    let ready_b = StateNode {
        name: "readyB".into(),
        description: None,
        initial: None,
        entry: Vec::new(),
        exit: Vec::new(),
        transitions: vec![Transition {
            event: "taskB.complete".into(),
            target: Some("fired".into()),
            guard: Some(Guard {
                name: "sentry:s".into(),
            }),
            actions: Vec::new(),
            description: None,
            delay_ms: None,
            targets: Vec::new(),
        }],
        children: Vec::new(),
        node_type: StateType::Atomic,
        tags: Vec::new(),
        invoke: None,
        on_done: Vec::new(),
        output: None,
    };
    let machine = Machine {
        id: "onPartChain".into(),
        initial: "readyA".into(),
        context: ContextSchema { fields: Vec::new() },
        states: vec![ready_a, ready_b, atomic("fired")],
        setup: None,
    };
    let mut registry = GuardRegistry::new();
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| Ok(true)));
    let mut context = json!({});

    // taskB completes first: from the initial state the machine has no idea
    // taskA already fired (no buffering, no history) — nothing happens.
    let initial = StateValue::Atomic("readyA".into());
    assert_eq!(
        poke(
            &machine,
            &initial,
            "taskB.complete",
            &mut context,
            &registry
        )
        .unwrap(),
        None
    );

    // The caller threads the state forward: taskA then taskB, in order.
    let after_a = poke(
        &machine,
        &initial,
        "taskA.complete",
        &mut context,
        &registry,
    )
    .unwrap()
    .unwrap();
    assert_eq!(after_a, StateValue::Atomic("readyB".into()));
    let after_b = poke(
        &machine,
        &after_a,
        "taskB.complete",
        &mut context,
        &registry,
    )
    .unwrap()
    .unwrap();
    assert_eq!(after_b, StateValue::Atomic("fired".into()));

    // Conclusion: an on-part-accumulating machine is a *persistent, per-
    // criterion stateful artifact* — its accumulation is the StateValue the
    // caller must keep across applies. Restingstate offers no event-history /
    // buffering primitive and guards cannot observe the StateValue (their
    // signature is (context, event)), so accumulation either lives in such
    // caller-threaded machine state or in engine-side RunState. Keeping it in
    // RunState (replay-derived, stateless w.r.t. instances) and using only the
    // machine / registry call for the firing decision is the narrow seam.
}

// ---------------------------------------------------------------------------
// Q4 — error mapping evidence
// ---------------------------------------------------------------------------

#[test]
fn q4_guard_error_maps_back_to_engine_error_expression_preserving_the_error() {
    let mut registry = GuardRegistry::new();
    let expression = parse("data.score > 5");
    registry.register(if_part_guard("sentry:s", expression.clone()));

    let ctx = json!({ "data": { "note": "y" } });
    let direct = {
        let scope = feel_scope_from_json(&ctx).unwrap();
        expression.evaluate_bool(&scope).unwrap_err()
    };
    assert!(
        matches!(direct, ExpressionError::Evaluation { .. }),
        "missing-field comparison must be an evaluation error, not a bool"
    );

    // Route the same evaluation through the fallible-guard path and map back.
    let guard_error = registry
        .evaluate_fallible("sentry:s", &ctx, &json!({}))
        .unwrap_err();
    let engine_error = map_guard_error(&guard_error);

    // The pinned engine test asserts `matches!(error, EngineError::Expression(_))`;
    // the mapping must keep producing that variant with the SAME inner error.
    assert!(
        matches!(engine_error, EngineError::Expression(_)),
        "{engine_error:?}"
    );
    assert_eq!(engine_error, EngineError::Expression(direct));

    // A non-FEEL guard error (no downcastable ExpressionError) degrades into a
    // best-effort Expression::Evaluation message — still EngineError::Expression.
    let mut registry = GuardRegistry::new();
    registry.register(GuardImpl::new_fallible("sentry:s", |_, _| {
        Err("boom".into())
    }));
    let guard_error = registry
        .evaluate_fallible("sentry:s", &json!({}), &json!({}))
        .unwrap_err();
    assert!(matches!(
        map_guard_error(&guard_error),
        EngineError::Expression(_)
    ));
}

#[test]
fn q4_engine_error_stays_clone_and_partial_eq_despite_guard_error() {
    // GuardError is Debug-only, so EngineError must not store one. The mapping
    // clones the downcast ExpressionError, keeping EngineError's derives.
    fn assert_clone_partial_eq<T: Clone + PartialEq>() {}
    assert_clone_partial_eq::<EngineError>();
}
