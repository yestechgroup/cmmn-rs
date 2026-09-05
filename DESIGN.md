# cmmn-rs — Design Notes (M1: Vertical Slice)

A CMMN 1.1 case engine in Rust: **domain metamodel + event-driven runtime**, with
JSON as the canonical interchange/persistence boundary (XML import deferred).

## Architecture

```
cmmn-json (JSON IR boundary)      →  cmmn-core (definitions, runtime, events)  →  cmmn-engine (sentries, transitions)
```

- `cmmn-core` — canonical IR. Definitions ("what can happen") are strictly
  separated from runtime instances ("what is happening").
- `cmmn-json` — serde boundary; models are serializable, inspectable, versionable.
- `cmmn-engine` — `CaseEngine::start()` / `CaseEngine::apply(case, event) ->
  Result<Vec<CaseEvent>>`; runtime state is a projection of the event stream.

## Key decisions

1. **Definition/instance split.** `TaskDefinition` vs `TaskInstance`, etc.
   Multiple simultaneous occurrences of one plan item definition are supported.
2. **Enums over inheritance.** `PlanItemDefinition` is a Rust enum
   (`Task | Stage | Milestone | EventListener`), not a UML hierarchy.
3. **Flat graph storage.** `IndexMap<PlanItemDefinitionId, PlanItemDefinition>`
   with stages holding `children: Vec<PlanItemDefinitionId>` references.
4. **Criteria reference sentries** (close to CMMN 1.1: `Criterion` → `SentryRef`),
   rather than embedding sentries directly in plan items.
5. **Expressions are data, not closures.** `Expression { language, source, ast }`;
   FEEL parsed at model-load time via `dsntk-feel-parser`, evaluated via
   `dsntk-feel-evaluator`. Closures would break serialization/inspection.
6. **State machines with guarded transitions.** State fields are private;
   `transition(&mut self, event) -> Result<Vec<CaseEvent>, TransitionError>`.
   States/transitions follow the OMG CMMN 1.1 spec (formal/2016-06-01),
   not invented simplifications. See `docs/spec-notes.md`.
7. **Event-sourced runtime.** Engine drains a queue of consequential events until
   quiescent. `CaseInstance.history: Vec<CaseEventRecord>`.

## M1 scope (vertical slice)

- Plan items: Task, Stage, Milestone, EventListener
- Sentries: on-parts (plan item + standard events, case-file item transitions)
  with optional if-part (FEEL)
- Case file: hierarchical items with create/update/delete transitions driving sentries
- Human task actions: enable/start/complete/suspend/resume/terminate/disable
- Milestones, stage entry/exit criteria, auto-complete
- Case lifecycle: Active → (Completed | Terminated | Suspended)
- Basic structural validation at model load

## Deferred (M2+)

- Discretionary plan items + planning tables
- Parameter mapping / binding, process & case task implementations, decision tasks (DMN)
- Repetition / required / manual-activation rules
- `cmmn-cli`, `cmmn-xml` (CMMN 1.1 XSD import), `cmmn-di`
- Persistence/backends (the event log is the seam)

## Conventions

- IDs: newtypes via `define_id!` in `cmmn_core::ids` (serde-transparent strings).
- Errors: per-module `thiserror` enums (`DefinitionError`, `ExpressionError`,
  `TransitionError`, `EngineError`).
- All public types derive `Debug, Clone, Serialize, Deserialize` where practical.
- Timestamps: `chrono::DateTime<Utc>`.
- Doc comments on public items; minimal inline comments.

## Engine (M1 event-driven layer, cmmn-engine)

`CaseEngine` owns a validated `CaseDefinition` with eagerly parsed sentry
if-parts (invalid FEEL fails construction) and precomputed reverse indexes
(watched source → on-parts; sentry → criteria). `start()` / `apply(case,
action, at)` translate a `CaseAction` into guarded core transitions, then run
a quiescence loop (safety cap 10,000 passes → `DidNotQuiesce`):

1. sentry evaluation until a full scan fires nothing (cascades settle within
   the phase),
2. activation: unconditional Stage/Task children of stages started during
   this apply are enabled (Table 8.7: missing entry criterion = TRUE, MAR
   default TRUE → `enable`),
3. nested-stage auto-completion (Table 8.12),
4. case auto-completion via the core `complete` transition.

- **Sentry state = replay, no engine-side run state.** The engine is
  stateless w.r.t. instances: at the start of every apply, on-part
  accumulation and one-shot criterion consumption are rebuilt from
  `case.history()`, and events emitted during the current apply are folded in
  incrementally. Firing emits `CaseEvent::SentrySatisfied` (one per
  criterion) and — because the history is the replay input — the engine
  appends that event to `case.history` (public field) alongside the core's
  own records, keeping sequences monotonic.
- **Arming is checked at evaluation time**: entry criteria fire only while
  the owner is `Available`, exit criteria while it is `Active` (§8.5; the
  root stage is `Active` exactly while the case is). On-part occurrences
  accumulate globally — replay cannot reconstruct per-event arming windows.
- **§8.2 defaults implemented** (spec-notes): (1) a FALSE if-part does *not*
  reset accumulation — fully accumulated, unconsumed, armed criteria
  re-evaluate every pass, so later case-file data can fire them (§8.2.1);
  (2) no buffering while disarmed at the criterion level (§8.2.2,
  spec-literal), modulo the global accumulation above; (3) MAR default TRUE
  — entry-criterion fires dispatch `enable` (Stage/Task) / `occur`
  (Milestone/EventListener), so sentry-gated items wait in `Enabled` for a
  human `Start`; exit-criterion fires dispatch `exit`.
- **Replay approximation:** `PlanItemStarted/Terminated/Suspended/Resumed`
  history events map to both of their paired standard events
  (`Start|ManualStart`, `Terminate|Exit`, `Suspend|ParentSuspend`,
  `Resume|ParentResume`) because the domain events do not distinguish them.
- **Case file → FEEL scope:** every case file item is exposed under both its
  definition id and its name (`trustees` *and* `Trustees`), children merged
  into parent object values, arrays passed through for multi-multiplicity
  items; `count(trustees) > 0` evaluates against update payloads (unit-test
  pinned). Case file items start in Ø — `Create` before `Update`.
- **Auto-completion:** nested `Active` stage with `auto_complete = true`
  completes when no child is `Active`/`Enabled`/`Suspended` (dormant
  `Available` children are abandoned; the spec-literal "no Active children"
  reading would complete a freshly started stage instantly, so M1 blocks on
  `Enabled`); with `auto_complete = false` when all children are settled.
  The case completes when the plan model is `auto_complete` and no item is
  `Active`/`Enabled`/`Suspended` (matching the core `complete` guard).
- **Build config note:** `serde`/`serde_json` were added to cmmn-engine
  dependencies because `CaseAction` carries `Option<serde_json::Value>`.
