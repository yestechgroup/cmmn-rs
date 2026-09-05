# AGENTS.md

Rust workspace (edition 2024), CMMN 1.1 case engine. Three crates: `cmmn-core` (metamodel, runtime, state machines, FEEL), `cmmn-json` (serde boundary), `cmmn-engine` (event-driven engine). Dependency direction: `cmmn-json → cmmn-core ← cmmn-engine`; `cmmn-engine` dev-depends on `cmmn-json` for tests.

## Commands

```sh
cargo test --workspace                          # full suite (~126 tests, fast, no services)
cargo test -p cmmn-engine                       # one crate (unit + E2E)
cargo test -p cmmn-engine --test trust_onboarding_e2e   # the E2E scenario only
cargo clippy --workspace --all-targets && cargo fmt --check
```

Run fmt last or alongside tests; `cargo fmt` differs from agent-written formatting.

## Conventions that differ from defaults

- Library code must not use `unwrap()`/`expect()` — workspace clippy warns on them. Tests are exempt (idiomatic unwraps there).
- All public types derive `Debug, Clone, Serialize, Deserialize`; IDs are serde-transparent newtypes via `define_id!` in `cmmn_core::ids`. Add new IDs there, not ad hoc.
- Errors are per-module `thiserror` enums (`DefinitionError`, `ExpressionError`, `TransitionError`, `EngineError`, `JsonError`).

## CMMN semantics: trust docs/spec-notes.md, not memory

`docs/spec-notes.md` was verified against the OMG CMMN 1.1 spec PDF (formal/2016-06-01) + official XSD + Camunda/Flowable cross-checks. It is authoritative. Known traps where intuition or GitHub issue #1 is wrong:

- `ParentTerminate`/`ParentComplete` do not exist (XSD has 17 `PlanItemTransition` values; parent termination arrives as `exit`/`terminate`).
- Milestone states: Available/Suspended/Completed/Terminated only — no InProgress.
- `suspend` is legal from Active only; ManualActivationRule defaults to TRUE (entry criteria enable tasks, humans start them).
- ManualActivationRule FALSE means **auto-`start`** (entry fires → Available → Active, Table 8.8), NOT "item stays Available" — a natural but wrong reading; only a *not-yet-fired* criterion leaves an item Available for a human `enable`.
- Repetition on `complete`/`terminate` applies only to Stage/Task **without entry criteria** (Table 8.8); `exit` never repeats, and entry-criterion-driven repetition (§8.6.4 first path, incl. milestones) is deferred — see DESIGN.md "Behavior rules".
- Entry/exit criteria are `Criterion` elements that *reference* sentries; sentries live flat in `CasePlanModel`.
- Event listeners are **criterion-free by spec** (Table 5.24: no entry *or* exit criteria on EventListener plan items; no exit criteria on milestones) — validation rejects them. A timer's clock therefore cannot be gated by entry criteria; the spec's hook is `timerStart` (deferred).
- Timers are **caller-driven**: no engine-side scheduling, no timer state — `CaseEngine::timer_deadlines`/`due_timers` derive absolute deadlines from definition + instance state + history, and `CaseAction::TimerFired` validates (active case, Timer def, armed, `at ≥ deadline`) before dispatching plain `occur`. Arming rule: instance `Available` + all ancestors `Active`; anchor = max(instance `created_at`/last `PlanItemResumed`, ancestors' `started_at`); suspension disarms and a `resume` restarts the full duration (spec-silent; our documented rule). `UserEvent` works only on `User` listeners. No `CaseEvent::TimerFired` exists — an expired timer is a `PlanItemOccurred` like any occurrence.

State changes must go through guarded `transition()` methods (state fields are private); never mutate states directly. Propagation/cascade semantics follow spec Table 8.9 and are implemented in `CaseInstance::dispatch_plan_item_event`.

## Serialization gotchas

- Expression ASTs are `#[serde(skip)]`. Deserializing with plain serde yields expressions without ASTs — use `cmmn_json::deserialize_case_definition` (parse + validate + rehydrate), or call `rehydrate_case_definition`.
- `serde_json` lacks `preserve_order`, so `to_value` alphabetically sorts map keys (IndexMap order lost). String paths (`to_string_pretty`) preserve order. `crates/cmmn-json/fixtures/trust-onboarding.case.json` is byte-exact-test-verified — regenerate it via `to_string_pretty` if definition types change, don't hand-edit blindly.
- dsntk FEEL quirk: the lexer decides dotted-path vs. name at parse time from the scope, so evaluation re-parses the source against the runtime scope; the eagerly parsed AST is load-time validation only. FEEL scope keys = case file item id AND name (both).
- Runtime case file items start empty: `CaseFileCreate` must precede `CaseFileUpdate` for an item.

## Engine design invariant

`CaseEngine` is stateless w.r.t. instances: sentry on-part accumulation and one-shot consumption are derived by replaying `case.history()`. Consequence: `SentrySatisfied` events MUST be recorded in history or replay breaks. Don't add engine-side mutable state without a persistence story.

## Scope discipline (M2)

Deferred features are listed at the bottom of DESIGN.md (discretionary stages, planning into non-Active contexts, timer start triggers, parameter mapping, DMN tasks, XML import, CLI, persistence). Check there before inventing fields.

Planning-specific traps:

- `CaseInstance::start` instantiates only the **containment tree** (root + recursive stage children). Definitions referenced only by discretionary items get instances only when planned — don't reintroduce all-definitions instantiation.
- Planning contexts must be `Active`; `CaseAction::Plan` targets the context stage instance (or, for User-task contexts, that task's parent stage). Roles on planning options are advisory (engine has no actor).
- Applicability rule evaluation errors count as "not applicable" (a gate), not as engine errors.
