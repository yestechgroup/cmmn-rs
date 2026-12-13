# cmmn-rs — Design Notes (M2)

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
   not invented simplifications. See `docs/spec-notes.md`. The plan item
   lifecycles are expressed as flat restingstate statecharts and decided by
   the restingstate interpreter (`crates/cmmn-core/src/state_machine.rs`);
   see "Restingstate integration" below for what that covers and what stays
   engine-side.
7. **Event-sourced runtime.** Engine drains a queue of consequential events until
   quiescent. `CaseInstance.history: Vec<CaseEventRecord>` (private; read via
   `history()`, appended to only by guarded transitions and
   `record_engine_event`).
8. **Instance ids are a run parameter.** Runtime instance ids
   (`PlanItemInstanceId`/`CaseFileItemInstanceId`) are minted through an
   injected `cmmn_core::ids::IdAllocator` (default: `UuidAllocator` →
   UUIDv4, preserving the original behavior) instead of being hard-coded
   UUID calls in the core. The allocator is plumbing only — never stored on
   the case (a serialized `CaseInstance` carries no allocation state) — and
   engine decisions never depend on the concrete ids (the replay
   invariant), so a deterministic allocator (`SequentialAllocator`: `id-0`,
   `id-1`, ...) makes whole runs — instances *and* event logs —
   byte-reproducible. Deterministic continuation after a reload resumes the
   numbering at the ids the snapshot already holds. Entry points: core
   `CaseInstance::start_with_allocator` /
   `create_plan_item_instance_with_allocator` / `CaseFile::instantiate_with`,
   engine `CaseEngine::start_with_allocator` /
   `apply_with_allocator` (a per-apply parameter — no engine-side state),
   service `CaseService::start_case_with_allocator` /
   `apply_case_with_allocator`. The plain `start`/`apply` methods keep their
   signatures and mint UUIDs as before. Pinned by the replay determinism
   tests (`crates/cmmn-engine/tests/replay_invariant.rs`): two engines fed
   fresh sequential allocators through identical action walks stay
   byte-identical after every step.

## M1 scope (vertical slice)

- Plan items: Task, Stage, Milestone, EventListener
- Sentries: on-parts (plan item + standard events, case-file item transitions)
  with optional if-part (FEEL)
- Case file: hierarchical items with create/update/delete transitions driving sentries
- Human task actions: enable/start/complete/suspend/resume/terminate/disable
- Milestones, stage entry/exit criteria, auto-complete
- Case lifecycle: Active → (Completed | Terminated | Suspended)
- Basic structural validation at model load
- Item controls (Table 5.51): ManualActivationRule, RequiredRule,
  RepetitionRule — stored in cmmn-core, evaluated in cmmn-engine (see below)

## Behavior rules (M2: ManualActivation / Required / Repetition)

`PlanItemDefinition.control: Option<PlanItemControl>` carries the three rules
(`Rule { condition: Option<Expression> }`; condition-less rule = always TRUE).
The root case plan needs no extra field: the XSD `casePlanModel` is a `tStage`
whose controls ride on its `planItem` wrapper, and in this IR the root stage
*is* a `PlanItemDefinition` entry of the plan model. Core only stores rules and
validates applicability (Table 5.51/5.55: no rules on event listeners, no MAR
on milestones, repetition needs an on-part entry sentry or no entry criteria);
the ENGINE evaluates them against the case-file FEEL scope.

- **Rule values are evaluated at decision time** (with the case file as it is
  at that moment), not captured at `create` and maintained (Table 8.8 says
  "SHOULD be maintained"): the engine keeps no per-instance mutable state, so
  decisions must stay derivable from definition + history + case file. For
  monotone conditions both readings agree.
- **ManualActivationRule** (§8.6.2, Table 8.8): at the moment an entry
  criterion fires — or Table 8.7's missing-entry-criterion TRUE — MAR TRUE
  dispatches `enable` (wait in `Enabled` for a human), MAR **FALSE dispatches
  `start`** (auto-activate to `Active`). One decision point shared by the
  sentry-firing and stage-activation phases. Milestones/listeners ignore MAR
  (`occur` regardless). Defaults: absent rule = TRUE (Table 5.51).
- **Criterion-free milestones** (Table 8.7 missing entry criterion = TRUE,
  Table 8.11 `occur`): a milestone without entry criteria `occur`s as soon as
  its parent stage instance is `Active` — root milestones on the first pass
  of `start`, nested ones when their stage starts. Event listeners never get
  this treatment (criterion-free by spec; they occur via user event/timer).
- **RequiredRule** (§8.6.3, Table 8.12): an instance whose RequiredRule
  evaluates TRUE must be settled (`Disabled`/`Completed`/`Terminated`/
  `Failed`) before its stage completes; stage `auto_complete = true` also
  still requires no `Active` child (plus the M1 refinement of blocking on
  `Enabled`/`Suspended`); non-required dormant `Available` items are
  abandoned. Case completion (auto and worker-requested) uses the same
  required-aware blocker set; `CompleteCase` reports blockers as
  `CaseNotCompletable`. Default: FALSE.
- **RepetitionRule** (§8.6.4, Table 8.8): for Stage/Task definitions with NO
  entry criteria, reaching `Completed` via `complete`/`terminate` re-evaluates
  the rule and creates a fresh `Available` successor (new
  `PlanItemInstanceId`, `PlanItemCreated` event — observable as the `create`
  standard event). The successor then goes through the ordinary
  activation/entry flow (MAR decides `Enabled` vs `Active`). Default: FALSE.
  Eligibility is tracked at the dispatch sites (worker/auto completes and
  terminates), so `exit` never repeats per the spec's `exit` row, and
  replay needs no extra state. The repetition rule is re-evaluated with the
  current case file, so case-file-bounded conditions (`count(x) < 3`)
  terminate the chain; the quiescence cap still guards pathological
  definitions (e.g. an always-true repeated auto-complete empty stage).
- **Deferred (needs per-instance criterion consumption + arming windows in
  the replay model):** entry-criterion-driven repetition (§8.6.4's first
  path, incl. milestone repetition) — with today's definition-level one-shot
  consumption, a successor's entry criterion could fire at most once ever,
  and global on-part accumulation would fire it on stale occurrences.

## Discretionary planning (M2b, §5.4.9 / §8.7, cmmn-engine)

Planning tables (`CasePlanModel.planning_tables`), discretionary items
(`discretionary_items`), and applicability rules (`applicability_rules`) live
flat in the plan model, mirroring the sentry flattening. A planning table's
`context` says which stage (incl. the case plan model root) or User task it
belongs to; its `items` are discretionary item references in presentation
order. Validation enforces: context definitions exist and are a Stage / User
task (one table per context), items resolve, discretionary `definition_ref`s
resolve to **Task** definitions, and role/applicability refs resolve.

Engine surface: `CaseEngine::planning_options(case) -> Vec<PlanningOption>`
lists what may be planned right now; `CaseAction::Plan { item, context }`
plans an item into an `Active` stage instance (or `Active` User task
instance, whose **parent stage** receives the occurrence per §8.7). The
planned occurrence is a plain new instance of the referenced definition
(`PlanItemCreated` + audit `DiscretionaryItemPlanned` events) and then flows
through the ordinary entry-criterion/activation machinery.

Decisions and M2b scope cuts (documented deviations):

- **Instantiation at case start follows the containment tree.** Only
  definitions reachable from the root stage through stage children are
  instantiated by `CaseInstance::start`; definitions referenced only by
  discretionary items obtain instances when planned. (Before planning this
  was moot — no definition was ever unreachable.)
- **Planning into Active contexts only.** Table 8.13 permits planning while a
  stage is Available/Enabled/etc. with instantiation deferred until the stage
  becomes Active; that deferred-instantiation bookkeeping, plus
  reactivation-driven planning into a completed case plan model, is deferred.
  `planning_options`/`Plan` operate only on `Active` contexts and fail
  otherwise.
- **Discretionary stages deferred.** Table 5.37 allows a discretionary item
  to reference a Stage; instantiating one requires materializing its whole
  subtree at plan time. M2b restricts `definition_ref` to Tasks
  (`DiscretionaryDefinitionNotTask`). Discretionary-item-level control
  overrides are likewise deferred — planned occurrences follow the referenced
  definition's own control and criteria.
- **Roles are advisory.** `authorized_roles` are advertised on
  `PlanningOption` but not enforced by the engine (it has no actor concept),
  matching `TaskDefinition.required_role`.
- **Applicability rules gate both listing and action.** All applicability
  rules of the table and the item must evaluate TRUE for the item to be
  listed or planned. A rule that cannot be evaluated against the current
  case file (e.g. its case file item is not created yet) counts as *not
  applicable* — applicability is a gate, not a query.
- **Contexts indexed once.** `CaseEngine::new` builds a context-definition →
  planning-table index and eagerly parses applicability rule conditions
  (bad FEEL fails construction), like sentry if-parts.

## Timer event listeners (M2c, caller-driven, §5.4.2.1 / Table 8.11)

The engine never schedules internally — it exposes *derived* deadlines and
accepts injected fires:

- **Model.** `EventListenerDefinition::Timer { duration_iso }` stores a
  literal ISO-8601 duration string. Deviation from spec Table 5.19 (the
  `timerExpression` is an *expression* over ISO-8601 date/time/duration/
  interval; `timerStart` start triggers, Tables 5.20/5.21, and repeating
  intervals `R<n>/` are deferred — see "Deferred (M3+)"). Durations are
  parsed by `cmmn_core::duration::parse_iso8601_duration` at **engine
  construction** (bad ISO-8601 fails like bad FEEL); a `Timer` without a
  duration is rejected by `CaseDefinition::validate` (deviation: the spec
  leaves `timerExpression` optional — a duration-less timer could never
  elapse). `Y`/`M` (years/months) designators are rejected by the parser —
  their length is calendar-dependent and `chrono::Duration` is linear.
- **Lifecycle.** Timer listeners share the EventListener/Milestone table
  (Table 8.11: `Available`/`Suspended`/`Completed`/`Terminated`); elapsing =
  `occur` = the ordinary `occur` transition, observed by sentries as the
  `occur` standard event of the listener. Per spec there is **no timer
  on-part type**: `OnPart` subclasses are only `CaseFileItemOnPart` and
  `PlanItemOnPart` (§5.4.6), and downstream wiring happens through the
  listener's `occur`. A plan item defined by an EventListener must not carry
  entry or exit criteria (Table 5.24 — validation enforces it), so a timer
  starts listening on creation, not on a criterion. (The spec's hook for
  "start counting only when X happens" is `timerStart`, deferred.)
- **Arming rule (documented, replay-derived).** A Timer listener is armed
  while its instance is `Available` **and** every ancestor stage instance is
  `Active`; the engine instantiates the whole containment tree at case
  start, while per Table 8.11 an EventListener is *created* — starts
  listening — when its parent stage becomes `Active` (or at case start for
  children of the plan model). The timer's start instant is the later of the
  instance's own current-`Available`-window opening (`created_at`, or the
  timestamp of its most recent `resume` into `Available`, from history) and
  the `started_at` of each currently-`Active` ancestor.
- **Suspension (documented rule; spec-silent).** A `Suspended` listener is
  not armed (a suspended case performs no work and `Suspended` is not a
  waiting-to-elapse state), and every fresh entry into `Available` restarts
  the **full duration** — no countdown is kept across suspensions, keeping
  deadlines a pure function of definition + state + history (replay
  invariant). This is the "time is not elapsing while not listening" reading
  of Table 8.11; the spec has no timer-suspension semantics.
- **Engine surface (cmmn-engine).** `CaseEngine::timer_deadlines(case)`
  lists armed timers with absolute deadlines; `due_timers(case, at)` filters
  to those whose deadline `at` has passed. An external scheduler injects
  `CaseAction::TimerFired(instance)` with a timestamp `at ≥ deadline`;
  `apply` validates — active case, known instance, Timer definition, armed,
  due — then dispatches the ordinary `occur`. The resulting
  `CaseEvent::PlanItemOccurred` (no separate timer event) flows through the
  existing sentry/replay machinery, so a fired timer can enable downstream
  plan items or exit criteria (e.g. the fixture's `verification_timeout`
  exiting `verify_identity`). `CaseAction::UserEvent` is conversely
  restricted to **User** event listeners (`UserEventOnNonUserListener`);
  milestones fire only through their entry criteria (or, criterion-free, on
  stage activation).

## Task composition (M2d, §5.4.10.5–7, Table 8.8 — blocking Process/Case/Decision tasks)

ProcessTask, CaseTask, and DecisionTask invoke external behavior (a business
process, another case, a DMN decision). The engine stays event-sourced and
stateless, so the invocation itself is a **pluggable seam** whose *outcomes*
enter the event stream; nothing is executed on replay.

- **Model (cmmn-core).** `TaskDefinition` keeps its `task_type` tag and gains
  one optional payload field, `composition: Option<TaskComposition>`, where
  `TaskComposition::{Process, Case, Decision}` wraps `ProcessTaskDefinition` /
  `CaseTaskDefinition` / `DecisionTaskDefinition` (XSD `tProcessTask` /
  `tCaseTask` / `tDecisionTask`): the spec's `*Ref` (a plain string here —
  a registry key the executor resolves; `*RefExpression` deferred), the
  Task-base `isBlocking` (XSD default TRUE; Table 5.39), and
  `mappings: Vec<ParameterMapping>`. The `composition` field is
  `skip_serializing_if` absent on User/Empty tasks, so the M1 JSON shape
  stays byte-stable (fixture untouched). Validation: composition kind must
  agree with `task_type`; mapping `case_file_item`s must resolve; a
  non-blocking task MUST NOT carry output mappings (Table 5.39).
- **Parameter mapping (documented simplification of §5.4.10.2/5.4.10.3).**
  The spec's `Parameter` indirection — a task's input/output
  `CaseParameter`s (bound via `bindingRef` to case file items) mapped to the
  invoked element's own parameters — is replaced by direct directional
  bindings: `ParameterMapping { direction: Input|Output, parameter,
  case_file_item, transformation }`. `parameter` is the invoked-side name
  (executor-facing key); `case_file_item` is this case's bound item; an
  optional FEEL `transformation` rewrites the transferred value (scope: the
  value under its `parameter` name and under `value`; result converted back
  to JSON). Rehydrated and eagerly parsed like sentry if-parts.
- **Executor seam (cmmn-engine).** `trait TaskExecutor { fn execute(&self,
  &TaskRequest) -> Result<TaskResult, TaskExecutionError> }`, registered per
  `TaskCompositionKind` on the engine
  (`CaseEngine::with_task_executor(kind, Arc<dyn TaskExecutor>)`). Executors
  are a service seam, not engine state: they may be stateful, they are never
  serialized, and — critically — replay never re-invokes them. `TaskRequest`
  carries the case/task ids, kind, resolved `*Ref`, `is_blocking`, and the
  input mappings read from the case file at activation; `TaskResult` carries
  the output values and whether the invocation completed.
- **Invocation model (statelessness-preserving).** The executor is invoked
  *inside* `apply`/`start`, exactly once, at the moment a Process/Case/
  Decision task instance becomes `Active` (`start`/`manualStart` — the only
  first-activation transitions; a `resume` of an in-flight task must not
  relaunch it). The quiescence loop's task-execution phase scans the events
  of the current apply for `PlanItemStarted` on composed-task instances and
  invokes once per instance per apply (a local set — no engine-side state).
  Outcomes are recorded as ordinary history events:
  - `Ok(completed = true)` — output mappings are written first (the bound
    item is `create`d when still in Ø, `update`d otherwise — the case file
    create-before-update rule), then the instance completes
    (Table 8.8 `complete`). The completion/case-file events flow through the
    normal sentry machinery, so downstream criteria fire within the same
    apply. Executor-driven completions feed the repetition phase like
    worker completions, so Table 8.8's repetition-without-entry-criteria
    rule applies to composed tasks too.
  - `Ok(completed = false)` — in-flight: the blocking instance stays
    `Active`. M2d does not poll; the caller supervises the invocation
    externally and eventually completes the instance via the ordinary
    `CaseAction::Complete` (documented deferral of engine-supervised
    in-flight execution).
  - `Err` — the instance is **faulted** (`Active` → `Failed`, Table 8.8
    `fault`: exception/software failure, never propagates), mirroring the
    spec's fault-on-unresolvable-reference requirement (§5.4.10.5–7). The
    apply succeeds and reports the `PlanItemFaulted` event.
  - No executor registered for the kind → the apply fails with
    `EngineError::UnsupportedTask` (never silently hangs). A failure raised
    mid-quiescence can leave the events emitted up to that point recorded —
    the engine's apply is not transactional around evaluation errors (as for
    if-part errors).
  - Because the execution phase runs *after* the auto-completion phases in
    each loop pass, an executor completion is always followed by a fresh
    sentry pass before the case can auto-complete (a milestone watching the
    task fires before the case plan closes).
- **CaseTask child cases.** A CaseTask references a case definition by
  `case_ref` (a registry key). M2d does not run child cases inside the
  engine: the executor is expected to stand in for the child-case lifecycle
  (an app-provided factory that runs the referenced case to completion and
  returns its outputs); cross-case event propagation and non-blocking
  CaseTasks are deferred (see below). All three kinds share the exact same
  seam, so a DecisionTask is executed by plugging a DMN evaluator (e.g.
  dsntk) into the engine; cmmn-engine itself has no DMN dependency.
- **Non-blocking tasks.** `is_blocking = false` is carried to the executor
  (which may launch-and-return). Without output mappings the completed path
  is identical to a blocking task's; a non-blocking task whose executor
  reports not-completed has no M2d completion trigger and will stay `Active`
  — treat non-blocking as "must complete in the invocation" for M2d.

## Persistence & change notifications (M3, cmmn-engine `store`)

The event log is the persistence seam, and the whole running case is the
unit of persistence: `CaseInstance` (plan items, case file, history) is
serde, so a repository stores and restores it wholesale and the engine —
stateless w.r.t. instances — continues a restored case from its history.

- **Repository trait (`CaseRepository`).** `load(case_id)`,
  `save(case, expected_sequence)`, `delete(case_id)`, `list()`. Saving is a
  compare-and-swap: the stored per-case **sequence** is the number of
  records in the stored history (the sequence number the engine would
  assign next), and `expected_sequence` must match it — `None` creates the
  case (`AlreadyExists` when stored), `Some` overwrites (`NotFound` when
  absent, `Conflict { expected, actual }` when stale). Snapshot-based
  storage is acceptable by design: the trait is the deliverable, and the
  repository's load is expected to return the case exactly as saved (the
  sqlite implementation also verifies row↔body consistency, reporting
  `Corrupt`/`Deserialize` instead of loading a broken case).
- **Service (`CaseService`)** gives applications one call per operation:
  `start_case` / `apply_case` run **load → apply → save → notify** against
  an owned `CaseEngine` and an `Arc<dyn CaseRepository>`. A conflict means
  another writer won — retry from a fresh load (an `apply_case` reloads
  every time, so a plain retry suffices).
- **Change notifications (synchronous).** `CaseEventSubscriber::on_events
  (case_id, records)` registered on the service (thread-safe registry).
  Subscribers are invoked in registration order with the exact
  `[CaseEventRecord]`s the operation appended — after the save succeeded,
  so they never see unpersisted events (an engine error or a repository
  conflict leaves them silent) — and per-case sequences are contiguous, so
  subscribers can order/merge notifications and detect gaps. Embedded and
  synchronous by design: async fan-out (queues, websockets) is the
  application's job. A panicking subscriber propagates.
- **SQLite reference implementation (`SqliteCaseRepository`, feature
  `sqlite` of cmmn-engine; rusqlite bundled).** One row per case
  (`cases(case_id TEXT PRIMARY KEY, definition_id TEXT NOT NULL,
  sequence INTEGER NOT NULL, body TEXT NOT NULL)`, body = case JSON).
  Overwrites are a single atomic conditional `UPDATE ... WHERE sequence =
  ?`, so compare-and-swap holds even across separate connections to one
  database file; the connection is mutex-guarded and a `busy_timeout`
  absorbs cross-connection lock contention. `open_in_memory()` for tests,
  `open(path)` for files. Default builds stay lean — `rusqlite` is only
  compiled with the feature; `cargo test -p cmmn-engine --features sqlite`
  runs the sqlite suite.
- **Plan item state interchange: the bare `state` string, not per-instance
  restingstate envelopes.** Plan item instances still persist their machine
  state as the byte-compatible `"state":"Available"`-style field (the serde
  shape the pre-restingstate enum produced), even though the lifecycles are
  now restingstate machines. This is a deliberate format decision: the
  current machines are flat, atomic, delay-free, and declare no context
  fields, so a restingstate persisted snapshot of one has no *behavioral*
  content beyond its `value` — `history` is always empty (no history
  pseudostates), `context` is `{}`, and `entry_times` is never consulted
  (no `delay_ms` transitions; the fresh-interpreter value is a constant).
  Switching the repository body to per-instance versioned envelopes would
  therefore pad every stored plan item with ~5 (constant/empty) keys for no
  information.
  The seam is instead `PlanItemInstance::restingstate_snapshot` /
  `restore_restingstate_snapshot`: produce/consume a restingstate persisted
  snapshot of an instance's machine state through the class machine's
  `Interpreter`, validated on restore by `Interpreter::restore_persisted`
  (rejects unknown state values, wrong version, invalid `history`/
  `entry_times` — the strict-load mirror of the serde `state` field). This
  proves today that the persistence boundary roundtrips losslessly through
  restingstate's own format — so a future machine that genuinely needs
  `history`/`entry_times`/context (compound or history states, after-delays)
  switches the interchange to these envelopes without re-plumbing — while
  keeping every stored case lean. Roundtrip and corruption tests live in
  `crates/cmmn-core/src/runtime/plan_item.rs`.
- **Core bug fixed for the log invariant.** Case-level transitions used to
  append every emitted event *twice* to the history (the core dispatch
  records, and `CaseInstance::transition` recorded the returned events a
  second time). Replay is idempotent, so this was invisible to the
  state machines — but a change log (and notification subscribers) must
  observe each event exactly once. `transition` now records only its
  direct-state branches; each apply appends exactly the events it returns
  (regression-pinned in `runtime/case.rs`).
- **Deferred.** An append-only event-sourced store (event rows, replay and
  upcasting across definition revisions, snapshot compression/pruning) is a
  larger design and stays out of scope; the snapshot row *is* the store
  today, and definition/version migration is a manual, explicit re-start of
  a case on a new engine. No per-event subscriber filtering, no async
  fan-out in-engine, no clustered/multi-writer coordination beyond SQLite's
  locking + the sequence CAS.

## Deferred (M3+)

- Discretionary stages, planning into non-Active contexts (incl.
  reactivation-driven planning at the case plan model), role enforcement
- Timer start triggers (`timerStart`/`StartTrigger`, §5.4.2.1), ISO-8601
  date/interval timer expressions and `R<n>/` repeating-interval repetition,
  entry-criterion-driven / milestone repetition (see above)
- Composition: engine-supervised in-flight executions (polling / completion
  callbacks — the M2d executor contract is invoke-once-at-activation),
  dynamic reference selection (`processRefExpression`/`caseRefExpression`/
  `decisionRefExpression`), child-case lifecycle inside the engine incl.
  cross-case parameter exchange and non-blocking CaseTasks, DMN evaluation
  in-engine, case-side parameter declarations (`CaseParameter` indirection)
- `cmmn-cli`, `cmmn-xml` (CMMN 1.1 XSD import), `cmmn-di`
- Persistence: event-sourced append-only store, event upcasting and
  definition/version migration, snapshot compression/pruning, async
  notification fan-out (see "Persistence & change notifications (M3)")

## Conventions

- IDs: newtypes via `define_id!` in `cmmn_core::ids` (serde-transparent strings).
- Errors: per-module `thiserror` enums (`DefinitionError`, `ExpressionError`,
  `TransitionError`, `EngineError`).
- All public types derive `Debug, Clone, Serialize, Deserialize` where practical.
- Timestamps: `chrono::DateTime<Utc>`.
- Doc comments on public items; minimal inline comments.
- `ExpressionLanguage` is an open string-backed enum (`Feel` | `Unsupported(name)`),
  serialized as a plain string, so a definition written against an unsupported
  language is *recognized* and rejected with `ExpressionError::UnsupportedLanguage`
  at parse/evaluation time instead of being silently parsed as FEEL (the old
  closed enum made the error unreachable). `cmmn_core::expression::ScopeError`
  is exported (pub use) so the engine/apps can name it; the engine keeps
  mapping it into `ExpressionError::DataConversion` at the boundary.

## Determinism & replay property tests

`crates/cmmn-engine/tests/replay_invariant.rs` pins the two load-bearing
properties of the architecture with deterministic, seeded walks (LCG; no
proptest dependency):

- **Two engines, one action walk, byte-identical runs.** Two `CaseEngine`s
  built from the same definition, driven by fresh
  `cmmn_core::ids::SequentialAllocator`s through identical pseudo-random
  action walks (mixed legal and deliberately illegal actions, a scripted
  fixture prologue reaching discretionary planning, and a synthetic
  definition with repetition/timers/if-parts), must stay fully equal after
  every step: cases, histories, timestamps, serialized JSON bytes, derived
  timer deadlines, and the events each apply returns. This is the
  statelessness + id-determinism claim in executable form — any hidden
  engine-side state would diverge the walks.
- **Reload equivalence at every checkpoint.** A control case lives in
  memory; a twin is re-serialized/re-deserialized after every apply and
  continues from the reloaded copy (its allocator resumed at the ids the
  snapshot holds). Both must agree step-by-step; a third test runs the same
  walk through `CaseService` + a repository (load → apply → save → notify),
  where a failed apply persists nothing and the local control restarts from
  the durable state, exactly like a caller retrying from a fresh load.

Honest scope: plan item *states* and case file *content* are stored on the
`CaseInstance` (the unit of persistence); only sentry bookkeeping is
replayed from history, so the meaningful replay statement is the
snapshot/restore equivalence above — not a pure rebuild-state-from-history
replayer (domain events merge paired standard events such as
`start`/`manualStart`, which no public API inverts).

## Restingstate integration: lifecycle machines decide transitions; sentry if-part firing rides the fallible-guard channel

Wave 1 moved plan item lifecycle decisions onto the restingstate kernel. The
Stage/Task machine (CMMN 1.1 Table 8.8) and the EventListener/Milestone machine
(Table 8.11) are flat atomic statecharts (`crates/cmmn-core/src/state_machine.rs`,
built once in `OnceLock`s); `PlanItemInstance::transition` delegates each
legality-and-target decision to a fresh `restingstate_core::Interpreter` via
`send_with_registry`, passing empty `GuardRegistry`/`ActionRegistry` values.

- The lifecycle machines are **condition-free by construction** (Wave 1: no
  guards, actions, delays, or children — the spec's lifecycle rows are pure
  `(event, source) → target` tables). The registries are therefore empty, and
  restingstate's defaults — a missing guard evaluates TRUE, a missing action is
  a no-op — reproduce exactly the "always legal, no side effects" behavior of the
  pre-restingstate hand-rolled tables. `PlanItemState` stays the typed projection
  the engine matches on; `parentResume` (dynamic target, Table 8.9 note 2),
  `create`, and `close` remain in code, as do all case-level transitions.
- **Persisted snapshots: kept at arm's length while the machines are flat.**
  The interpreter's `history` (history-pseudostate memory) and `entry_times`
  (delay arming) maps are *interpreter* state, and a `PlanItemInstance` keeps
  only the resulting atomic `StateValue` — each `transition` uses a fresh
  interpreter, so no per-instance interpreter bookkeeping survives. Because the
  flat machines never consult that bookkeeping, the instance's machine state is
  exactly its atomic value, which is why the persisted interchange format stays
  the bare `state` string (see "Persistence & change notifications (M3)"). The
  restingstate seam — `PlanItemInstance::restingstate_snapshot` /
  `restore_restingstate_snapshot` — produces and consumes the versioned
  `{value, context, history, entry_times, version}` envelope through a real
  `Interpreter` of the class machine: `restore_restingstate_snapshot` routes
  the snapshot through `Interpreter::restore_persisted`, so an unknown state
  value (including a state of the *other* lifecycle class), an unsupported
  `version`, and invalid `history`/`entry_times` are all rejected exactly as
  restingstate rejects them — the persisted-snapshot mirror of the strict
  `state`-field deserializer. A future machine that genuinely needs
  restingstate-side history/entry times (delays, compound/history states)
  roundtrips through this same envelope with no new plumbing.
- **Sentry if-part firing rides restingstate's *fallible* guard channel.**
  `GuardRegistry::evaluate` is a *total* predicate (`Fn(&Value, &Value) -> bool`;
  a missing guard defaults TRUE) with no error channel, and routing a CMMN if-part
  through it would collapse a FEEL evaluation error into a FALSE gate (spec-notes
  §8.2.1 documents only a boolean FALSE as "persist accumulation and re-evaluate
  later" — an error is not a FALSE; a FEEL *null*, by contrast, is FALSE — see
  below). Restingstate b902a0a therefore added
  **fallible** guards: `GuardRegistry::evaluate_fallible` runs
  `(context, event) -> Result<bool, GuardError>` predicates, a missing name is
  `Ok(true)`, and a `GuardError { guard_name, source }` carries the boxed error.
  The if-part **firing decision** — the narrow seam, not a per-criterion machine,
  since `RunState` already owns accumulation and one-shot consumption — now goes
  through that fallible channel: per apply (next to `RunState::replay`, because a
  `GuardRegistry` is neither `Clone` nor `Debug` and so cannot live on the
  `Debug + Clone` `CaseEngine`) `crate::sentry::build_if_part_registry(&self.if_parts)`
  builds a registry with one fallible guard per if-part-bearing sentry, named
  `sentry:<id>`; each guard closure captures the immutable parsed `Expression`
  (the case file reaches it via the per-call `context` argument) and evaluates it
  with `Expression::evaluate_condition` against a FEEL scope converted from the
  case-file context JSON (`crate::scope::case_file_scope_json`). A FEEL null
  result — typically a path into case file data that does not exist yet, which
  dsntk reports as a traced null — is **FALSE** (FEEL's "non-true is false"
  reading of conditions), so `flags.mode = "x"` before `flags` has a `mode`
  waits instead of failing the apply. Non-boolean non-null results, runtime
  parse failures, unsupported languages and scope-conversion failures stay
  errors. A guard `Err` is mapped by
  `crate::sentry::map_guard_error`: the `GuardError` source is downcast back to
  the original `ExpressionError` and wrapped as `EngineError::Expression`,
  aborting the apply unconsumed (regression-pinned in
  `crates/cmmn-engine/src/engine.rs`:
  `runtime_if_part_evaluation_error_aborts_the_apply_and_does_not_consume`).
  Condition-less sentries short-circuit to TRUE (the old `None => true`); no guard
  is registered on the lifecycle machines (their registries stay empty, and rule
  conditions like MAR/required/repetition — and applicability gates — still
  evaluate on the direct `Result` path).
- **Entry/exit-criterion observables stay event-derived.** When a criterion
  fires, `evaluate_sentries` dispatches the resulting plan item event through
  `CaseInstance::dispatch_plan_item_event`, and `PlanItemInstance::transition`
  returns `event.observable()` — the domain event already resolves the
  start-vs-manualStart-style pairings that replay and the history depend on, so
  observables are not (and should not be) produced by action registries on the
  lifecycle machines.

## Engine (M1 event-driven layer, cmmn-engine)

`CaseEngine` owns a validated `CaseDefinition` with eagerly parsed sentry
if-parts and rule conditions (invalid FEEL fails construction) and
precomputed reverse indexes (watched source → on-parts; sentry → criteria).
`start()` / `apply(case, action, at)` translate a `CaseAction` into guarded
core transitions, then run a quiescence loop (safety cap 10,000 passes →
`DidNotQuiesce`):

1. sentry evaluation until a full scan fires nothing (cascades settle within
   the phase),
2. activation: unconditional Stage/Task children of every Active stage
   (including the root and repetition successors) get the entry decision
   (Table 8.7: missing entry criterion = TRUE, MAR → `enable`/`start`),
3. repetition successors for instances that completed/terminated this apply
   (Table 8.8, see "Behavior rules" above),
4. nested-stage auto-completion (Table 8.12, required-aware),
5. case auto-completion via the core `complete` transition.

- **Sentry state = replay, no engine-side run state.** The engine is
  stateless w.r.t. instances: at the start of every apply, on-part
  accumulation and one-shot criterion consumption are rebuilt from
  `case.history()`, and events emitted during the current apply are folded in
  incrementally. Firing emits `CaseEvent::SentrySatisfied` (one per
  criterion) and — because the history is the replay input — the engine
  records that event through `CaseInstance::record_engine_event`, the core's
  sanctioned appender for engine-derived events (the `history` field is
  private), which validates the event's case id and keeps sequences
  contiguous. With `CaseEngine::with_unsatisfied_sentry_recording(true)`
  (opt-in, default off) an armed, accumulated, unconsumed criterion whose
  if-part evaluates FALSE is recorded as `CaseEvent::SentryNotSatisfied` the
  same way — at most once per criterion per apply, since FALSE criteria
  re-evaluate on every quiescence pass; `RunState` ignores it, so it is a
  pure audit record. `DiscretionaryItemPlanned` audit events (planning, §8.7) go
  through the same method.
- **Arming is checked at evaluation time**: entry criteria fire only while
  the owner is `Available`, exit criteria while it is `Active` (§8.5; the
  root stage is `Active` exactly while the case is). On-part occurrences
  accumulate globally — replay cannot reconstruct per-event arming windows.
- **§8.2 defaults implemented** (spec-notes): (1) a FALSE if-part does *not*
   reset accumulation — fully accumulated, unconsumed, armed criteria
   re-evaluate every pass, so later case-file data can fire them (§8.2.1);
   on-part-less sentries are vacuously accumulated, so their if-part is
   evaluated on every pass too, including the first pass of `start`;
   (2) no buffering while disarmed at the criterion level (§8.2.2,
   spec-literal), modulo the global accumulation above; (3) MAR default TRUE
   — entry-criterion fires dispatch `enable`/`start` per the rule
   (Stage/Task) or `occur` (Milestone/EventListener); exit-criterion fires
   dispatch `exit`.
- **Replay approximation:** `PlanItemStarted/Terminated/Suspended/Resumed`
   history events map to both of their paired standard events
   (`Start|ManualStart`, `Terminate|Exit`, `Suspend|ParentSuspend`,
   `Resume|ParentResume`) because the domain events do not distinguish them.
   This is why repetition eligibility (which must separate `terminate` from
   `exit`) is tracked at the dispatch sites instead of from
   `PlanItemTerminated` events. `PlanItemCreated` is exact: it maps only to
   `create`.
- **Case file → FEEL scope:** every case file item is exposed under both its
   definition id and its name (`trustees` *and* `Trustees`), children merged
   into parent object values, arrays passed through for multi-multiplicity
   items; `count(trustees) > 0` evaluates against update payloads (unit-test
   pinned). Case file items start in Ø — `Create` before `Update`. The same
   scope evaluates plan item rule conditions (MAR/required/repetition).
- **Auto-completion:** nested `Active` stage with `auto_complete = true`
   completes when no child is `Active`/`Enabled`/`Suspended` AND every
   required child is settled (dormant non-required `Available` children are
   abandoned; the spec-literal "no Active children" reading would complete a
   freshly started stage instantly, so M1 blocks on `Enabled`); with
   `auto_complete = false` when all children are settled.
   The case completes when the plan model is `auto_complete` and the
   required-aware blocker set is empty (matching the core `complete` guard
   plus the RequiredRule refinement, §8.6.3).
- **Build config note:** `serde`/`serde_json` were added to cmmn-engine
  dependencies because `CaseAction` carries `Option<serde_json::Value>`.
