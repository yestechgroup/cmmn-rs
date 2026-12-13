# AGENTS.md

Rust workspace (edition 2024), CMMN 1.1 case engine. Three crates: `cmmn-core` (metamodel, runtime, state machines, FEEL), `cmmn-json` (serde boundary), `cmmn-engine` (event-driven engine). Dependency direction: `cmmn-json → cmmn-core ← cmmn-engine`; `cmmn-engine` dev-depends on `cmmn-json` for tests.

## Commands

```sh
cargo test --workspace                          # full suite (~259 tests, fast, no services)
cargo test -p cmmn-engine                       # one crate (unit + E2E)
cargo test -p cmmn-engine --test replay_invariant   # determinism + reload-equivalence property walks (seeded, no proptest)
cargo test -p cmmn-engine --test trust_onboarding_e2e   # the E2E scenario only
cargo test -p cmmn-engine --test loan_approval_e2e     # the M2d composition E2E (mock executor)
cargo clippy --workspace --lib -- -D warnings && cargo clippy --workspace --all-targets && cargo fmt --check
cargo check --target wasm32-unknown-unknown -p cmmn-core -p cmmn-json -p cmmn-engine   # the engine runs as wasm (Cloudflare Workflows)
```

CI (`cargo test --workspace`, `cargo test -p cmmn-engine --features sqlite`,
`cargo clippy --workspace --lib -- -D warnings`, fmt, the wasm32 check) matches
`.github/workflows/ci.yml`; the toolchain is pinned in `rust-toolchain.toml`.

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
- Missing entry criterion = TRUE (Table 8.7) covers **milestones** too: a criterion-free milestone `occur`s as soon as its parent stage is Active (`activate_stage_children`; root milestones at `start`). Event listeners are excluded — they occur only via user event / timer.
- On-part-less (if-part-only) sentries are vacuously accumulated and evaluate their if-part on **every** quiescence pass, including the first pass of `start` (§8.5: "IfPart TRUE AND no OnParts").
- Event listeners are **criterion-free by spec** (Table 5.24: no entry *or* exit criteria on EventListener plan items; no exit criteria on milestones) — validation rejects them. A timer's clock therefore cannot be gated by entry criteria; the spec's hook is `timerStart` (deferred).
- Timers are **caller-driven**: no engine-side scheduling, no timer state — `CaseEngine::timer_deadlines`/`due_timers` derive absolute deadlines from definition + instance state + history, and `CaseAction::TimerFired` validates (active case, Timer def, armed, `at ≥ deadline`) before dispatching plain `occur`. Arming rule: instance `Available` + all ancestors `Active`; anchor = max(instance `created_at`/last `PlanItemResumed`, ancestors' `started_at`); suspension disarms and a `resume` restarts the full duration (spec-silent; our documented rule). `UserEvent` works only on `User` listeners. No `CaseEvent::TimerFired` exists — an expired timer is a `PlanItemOccurred` like any occurrence.
- Composition tasks (Process/Case/Decision, M2d) execute through the **`TaskExecutor` seam, once, at activation** inside `apply`: when a task instance becomes `Active`, the engine invokes the registered executor and records the outcome as ordinary events (case file writes + `complete`, or `fault`). Executor `Ok(completed = true)` completes the task; `Ok(completed = false)` leaves it `Active` (in-flight, caller-supervised — no polling); `Err` **faults** the task (Table 8.8 `fault` never propagates); no executor registered → `EngineError::UnsupportedTask`. Never re-invoke executors on replay or later applies (a per-apply `executed` set tracks invocations; the history, not the executor, is the source of truth). Executor-driven completions run in a quiescence phase *after* auto-completion so downstream sentries fire before the case auto-completes.
- `isBlocking` default is TRUE (Table 5.39, XSD); a non-blocking task MUST NOT carry output mappings (validation enforces). Mapping `transformation`s are FEEL expressions evaluated against a scope exposing the value under its `parameter` name and under `value`; they parse eagerly at engine construction (bad FEEL fails like sentry if-parts) and rehydrate via `rehydrate_case_definition`.

State changes must go through guarded `transition()` methods (state fields are private); never mutate states directly. Propagation/cascade semantics follow spec Table 8.9 and are implemented in `CaseInstance::dispatch_plan_item_event`.

## Restingstate kernel (waves 1–2): machines decide lifecycles; sentry if-part firing rides the fallible-guard channel

- Plan item lifecycles are flat, **condition-free** restingstate machines in `cmmn_core::src/state_machine.rs` (Stage/Task Table 8.8; EventListener/Milestone Table 8.11). `PlanItemInstance::transition` decides each event via a fresh `restingstate_core::Interpreter::send_with_registry` with **empty** `GuardRegistry`/`ActionRegistry` (missing guard → TRUE, missing action → no-op). Do NOT add guards/actions to these machines — the lifecycle has no conditions, and CMMN conditions are engine concerns.
- restingstate guards come in two flavors: **total `-> bool` predicates** (`GuardRegistry::evaluate`; missing guard → TRUE) and **fallible** `(context, event) -> Result<bool, GuardError>` predicates (`GuardRegistry::evaluate_fallible`; missing guard → `Ok(true)`, `GuardError { guard_name, source }` carries the boxed error). Sentry if-parts evaluate via `Expression::evaluate_condition`: a FEEL **null** — e.g. a path into case file data that does not exist yet (`flags.mode` before `flags` has a `mode`), which dsntk reports as a traced null / `ExpressionError::Evaluation` — is **FALSE** (FEEL's "non-true is false" reading of conditions; issue #6). A FALSE if-part persists accumulation and re-evaluates later (§8.2.1). *Genuine* errors (non-boolean non-null result, runtime parse failure, unsupported language, case-file → scope conversion) must abort the apply as `EngineError::Expression` and must NOT be collapsed into a FALSE gate. Rule conditions (MAR/required/repetition) keep strict `evaluate_bool` semantics. So never route if-part evaluation through the total `GuardRegistry::evaluate` (it swallows fallible errors as TRUE). The sentry if-part **firing decision** instead rides the fallible channel: per apply (next to `RunState::replay`) `crate::sentry::build_if_part_registry(&self.if_parts)` builds a `GuardRegistry` with one fallible guard per if-part-bearing sentry, named `sentry:<id>` (closure captures the immutable parsed `Expression`, evaluates it via `expression.evaluate_condition` against a FEEL scope converted from the case-file context JSON `crate::scope::case_file_scope_json`); `crate::sentry::map_guard_error` downcasts the `GuardError` source back to the original `ExpressionError` and wraps it as `EngineError::Expression`, aborting the apply unconsumed (regression-pinned in `runtime_if_part_evaluation_error_aborts_the_apply_and_does_not_consume`; the missing-path → FALSE side in `if_part_reading_a_missing_path_is_false_and_fires_once_the_data_arrives`). Condition-less sentries have no registered guard and short-circuit to TRUE. `RunState` (accumulation + consumption) is untouched; the lifecycle machines still register no guards.
- Criterion observables stay derived from the dispatched domain event (`event.observable()`), not from action registries: the domain event already carries the start-vs-manualStart-style pairings replay depends on.
- Do NOT switch the repository's per-plan-item `state` to restingstate's per-instance versioned persisted envelopes. The flat lifecycle machines carry no `history`/`entry_times`/`context` content (no history pseudostates, no `delay_ms` transitions, empty context schema), so an envelope would be ~5 empty keys per stored plan item for no information. The byte-compatible bare `"state":"Available"` string stays the persisted interchange (strict on load via `deserialize_plan_item_state`). The restingstate seam is `PlanItemInstance::restingstate_snapshot` / `restore_restingstate_snapshot` (validated through `Interpreter::restore_persisted` — rejects unknown states/wrong version/invalid history); DESIGN.md "Persistence".

## Serialization gotchas

- Expression ASTs are `#[serde(skip)]`. Deserializing with plain serde yields expressions without ASTs — use `cmmn_json::deserialize_case_definition` (parse + validate + rehydrate), or call `rehydrate_case_definition`.
- `serde_json` lacks `preserve_order`, so `to_value` alphabetically sorts map keys (IndexMap order lost). String paths (`to_string_pretty`) preserve order. `crates/cmmn-json/fixtures/trust-onboarding.case.json` and `crates/cmmn-json/fixtures/loan-approval.case.json` are byte-exact-test-verified — regenerate them via `to_string_pretty` if definition types change, don't hand-edit blindly.
- dsntk FEEL quirk: the lexer decides dotted-path vs. name at parse time from the scope, so evaluation re-parses the source against the runtime scope; the eagerly parsed AST is load-time validation only. FEEL scope keys = case file item id AND name (both).
- Runtime case file items start empty: `CaseFileCreate` must precede `CaseFileUpdate` for an item.

## Engine design invariant

`CaseEngine` is stateless w.r.t. instances: sentry on-part accumulation and one-shot consumption are derived by replaying `case.history()`. Consequence: `SentrySatisfied` events MUST be recorded in history or replay breaks. The opt-in `SentryNotSatisfied` audit event (`CaseEngine::with_unsatisfied_sentry_recording(true)`, default off; at most once per criterion per apply) is recorded the same way but carries no replay meaning — `RunState` ignores it. Don't add engine-side mutable state without a persistence story.

The history is the event log: every `start`/`apply` appends exactly the events it returns, in order, exactly once — case-level `transition()` records only its direct-state branches because the dispatch paths already record (a second top-level record used to duplicate every event of case-level transitions; replay is idempotent so state machines never noticed, but notification consumers do). Keep it that way; the persistence layer (`crate::store`, M3) notifies subscribers with the history slice of an apply.

The `history` field of `CaseInstance` is **private**. Engine-derived records (`SentrySatisfied`, `DiscretionaryItemPlanned`) must go through `CaseInstance::record_engine_event(event, at)` (validates the event's case id; assigns the next sequence), never by field push.

Instance ids are a **run parameter**, not a global: `CaseInstance::start_with_allocator`, `create_plan_item_instance_with_allocator`, `CaseEngine::start_with_allocator` / `apply_with_allocator` and the `CaseService::*_with_allocator` variants take a `&mut dyn cmmn_core::ids::IdAllocator`; the plain entry points wrap a `UuidAllocator` (old UUIDv4 behavior). The allocator must never be stored on the case. A deterministic run uses a fresh `SequentialAllocator` per side; continuing a *loaded* case resumes the counter at the ids the snapshot holds (plan_items + case_file items). Property-pinned in `crates/cmmn-engine/tests/replay_invariant.rs` (byte-identical two-engine runs; reload-after-every-apply equivalence; service round-trip equivalence).

## Encapsulation notes

- `history` is read via `CaseInstance::history()`; `plan_items`/`case_file` remain public fields (engine reads them; mutation goes through core methods).
- `ExpressionLanguage` is an open string-backed enum (`Feel` | `Unsupported(name)`), plain-string serde; `Expression::parse`/`evaluate` reject unsupported languages with `ExpressionError::UnsupportedLanguage` — never silently parse as FEEL. `cmmn_core::expression::ScopeError` is exported and nameable.

## Scope discipline (M2)

Deferred features are listed at the bottom of DESIGN.md (discretionary stages, planning into non-Active contexts, timer start triggers, in-flight/supervised composition execution, child-case lifecycle, DMN-in-engine, `*RefExpression`s, XML import, CLI, persistence). Check there before inventing fields.

Planning-specific traps:

- `CaseInstance::start` instantiates only the **containment tree** (root + recursive stage children). Definitions referenced only by discretionary items get instances only when planned — don't reintroduce all-definitions instantiation.
- Planning contexts must be `Active`; `CaseAction::Plan` targets the context stage instance (or, for User-task contexts, that task's parent stage). Roles on planning options are advisory (engine has no actor).
- Applicability rule evaluation errors count as "not applicable" (a gate), not as engine errors.
