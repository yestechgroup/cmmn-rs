# CMMN 1.1 Runtime Semantics — Spec Notes for cmmn-rs

Authoritative source: **OMG Case Management Model and Notation (CMMN), Version 1.1**,
OMG document `formal/2016-06-01` (https://www.omg.org/spec/CMMN/1.1/). Citations below use
section (§) and Table numbers of that document. The official XSD
(https://www.omg.org/spec/CMMN/20151109/CMMN11CaseModel.xsd) is cited as "XSD".

Cross-checked against (secondary, independent):
- Camunda 7 CMMN reference, "Plan Item Lifecycles" (docs.camunda.org/manual/7.24/reference/cmmn11/concepts/lifecycle/) — subset of the spec's lifecycles; matches on all implemented states/transitions.
- Flowable engine source, `org.flowable.cmmn.api.runtime.PlanItemInstanceState` (raw.githubusercontent.com/flowable/flowable-engine) — documents "plan item states according to the CMMN spec": active, available, enabled, disabled, completed, failed, suspended, terminated (+ non-spec extras).

Everything below is **VERIFIED** against the spec text unless explicitly marked
**UNVERIFIED** (spec-silent or engine-divergent points, collected in §8).

---

## 1. States

### 1.1 Shared plan-item states (§8.4, Table 8.4)

There are **nine** states used across Case, EventListener, Milestone, Stage, and Task
instances. Not every element type uses all nine:

| State | Kind | Description (condensed from Table 8.4) |
|---|---|---|
| `Active` | — | Behavior is being executed in the instance. |
| `Available` | — | Waiting for a Sentry to become TRUE or for an event to occur, so the instance can progress to its primary purpose (become Active or Enabled). |
| `Closed` | terminal | No activity; further planning not permitted. **Only available for the outermost Stage implementing the casePlanModel** (i.e. only the Case uses it). |
| `Completed` | semi-terminal for Case, terminal otherwise | No activity. A Case instance may return to Active via planning at the outermost Stage. |
| `Disabled` | semi-terminal | Case-worker decision to disable the instance because it may not be required. |
| `Enabled` | — | Waiting for a Case-worker decision to become Active or Disabled (manual activation). |
| `Failed` | semi-terminal | Exception or software failure. |
| `Suspended` | — | Case-worker decision to temporarily suspend work on an Active instance. |
| `Terminated` | terminal | Termination by exit criterion or case-worker decision. |

Semi-terminal states (Disabled, Failed) and terminal states (Closed, Completed, Terminated)
all count as "done" when computing completion of the enclosing Stage (§8.4, after Table 8.4).

### 1.2 Case instance (§8.4.1, Table 8.5)

States: `Active`, `Suspended`, `Completed`, `Terminated`, `Failed`, `Closed`.

Key points:
- The Case lifecycle **is** the lifecycle of the outermost Stage (the casePlanModel). The
  outermost Stage MUST NOT have entry criteria and skips `Available` — it goes directly to
  `Active` on case creation (§8.4.1, Table 8.6 `create` row).
- `Completed` is **semi-terminal** for the Case: re-activation is possible (planning,
  administrator, or `reactivate` transition).
- `Terminated` and `Closed` are terminal. `Closed` = no new activity, caseFileModel and all
  content **read only**, no new planning. Reached only via `close` from
  {Completed, Terminated, Failed, Suspended}.
- `Failed` is semi-terminal (exception/software failure).

### 1.3 Stage and Task (§8.4.2, Table 8.7)

States: `Available`, `Enabled`, `Disabled`, `Active`, `Suspended`, `Failed`, `Completed`,
`Terminated` (all except `Closed`).

Notes:
- A Stage/Task becomes `Available` when its parent Stage moves to Active, **or** when a
  sentry with an OnPart whose sourceRef is *outside* the enclosing Stage is satisfied (in
  which case all enclosing Stages up to that point activate recursively — Table 8.7).
- `Enabled` only happens when a `ManualActivationRule` evaluates TRUE at the moment the
  entry criterion becomes TRUE.
- **A missing entry criterion is considered TRUE** (Table 8.7, Available row) — i.e. a plan
  item with no entry criteria proceeds immediately (to Enabled or Active, per the manual
  activation rule).
- Active Stage invariant: contains ≥ 1 child in {Available, Enabled, Active, Suspended}, or
  `autoComplete = false` (Table 8.7).

### 1.4 Milestone (§8.4.3, Table 8.10)

States: `Available`, `Suspended`, `Completed`, `Terminated` — **only four**.

There is **no** `Enabled`, `Active`, or `InProgress` state for Milestones (this resolves a
question we had: the answer is that "achievement" *is* the `occur` transition
Available → Completed). Milestones:
- MUST NOT have exit criteria (Table 5.24), MUST NOT have a ManualActivationRule
  (Table 5.51); RequiredRule and RepetitionRule are allowed.

### 1.5 EventListener (§8.4.3, Table 8.10)

Same four states as Milestone: `Available`, `Suspended`, `Completed`, `Terminated`.
`Completed` = the event was triggered and consumed. EventListeners MUST NOT have entry
or exit criteria (Table 5.24); `occur` is how TimerEventListeners (time elapses) and
UserEventListeners (case worker raises the event) fire (§5.4.2).

**TimerEventListener model (§5.4.2.1, Tables 5.19–5.21; XSD `tTimerEventListener`):
VERIFIED.** The XSD/class model carry exactly two timer-specific attributes:
`timerExpression : Expression[0..1]` ("MUST evaluate to an ISO-8601 conforming
representation for date and time, duration, or interval") and `timerStart :
StartTrigger[0..1]`, where `StartTrigger` abstracts `CaseFileItemStartTrigger`
(Table 5.20: a `CaseFileItemTransition` on a CaseFileItem) and
`PlanItemStartTrigger` (Table 5.21: a `PlanItemTransition` on a PlanItem). There is
**no `timerType`/`TimerEventDefinition`/`timerTrigger`/`timerExpired` vocabulary in
CMMN 1.1** — those are BPMN 2.0 concepts; in CMMN an elapsed timer is simply the
listener's `occur` transition (Table 8.11). There is likewise **no timer on-part
type**: the only `OnPart` subclasses are `CaseFileItemOnPart` and `PlanItemOnPart`
(§5.4.6), so sentries observe a timer elapse through the listener plan item's
`occur`. Repetition for TimerEventListeners exists only via repeating intervals in
the expression ("R<n>/", §5.4.11.3) — deferred (DESIGN.md).

### 1.6 DiscretionaryPlanItem (brief; §5.4.9.2, §8.7)

A DiscretionaryItem has **no runtime instance and no state of its own** until a case worker
plans it. `definitionRef` MUST be a Task or Stage (Table 5.37 — never a Milestone or
EventListener). Once planned:
- If the containing Stage is `Active`, the item is instantiated **immediately** after
  planning completes; otherwise it is instantiated when the Stage next becomes Active
  (§8.7). The instance then follows the ordinary lifecycle of its definition type
  (Task/Stage tables above).
- Planning into a Stage is allowed while the Stage is in {Active, Available, Enabled,
  Disabled, Failed, Suspended}; into the casePlanModel while the Case is in {Active,
  Failed, Suspended, Completed, Terminated}; into a HumanTask only while `Active`
  (Table 8.13).

### 1.7 CaseFileItem (§8.3, Table 8.1)

States: `Available`, `Discarded` (terminal). That is all — CaseFileItems have no
suspension/activation; they are data, not behavior. (`Ø` = "not yet created" appears only
as the source of the `create` transition, not as a state.)

---

## 2. Transition tables

Transition names below are the spec's own (Table 8.6/8.8/8.11). The "standard event"
emitted (for OnPart matching, Table 5.31 PlanItemTransition) is shown where it differs from
the lifecycle transition name. CMMN's sentries observe *transitions*, so every row here is
potentially an observable event for other plan items' OnParts.

### 2.1 Task and Stage (§8.4.2, Table 8.8; combined by the spec — one lifecycle for both)

| Transition (spec name) | Event / trigger | From | To | Emits (standard event) / effects |
|---|---|---|---|---|
| `create` | Parent Stage becomes Active (or case start, or planning into Active stage, or repetition) | Ø | Available | `create`. RepetitionRule and RequiredRule MUST be evaluated here and value maintained (Table 8.8). |
| `enable` | Entry criterion TRUE **and** ManualActivationRule TRUE | Available | Enabled | `enable`. MAR MUST be evaluated here; RequiredRule re-evaluated here if current value FALSE (Table 8.8). |
| `start` | Entry criterion TRUE **and** ManualActivationRule FALSE | Available | Active | `start`. Children of a Stage are created (Table 8.9). |
| `disable` | Case worker decision | Enabled | Disabled | `disable`. |
| `manual start` | Case worker decision | Enabled | Active | `manualStart`. Children created if Stage (Table 8.9). |
| `suspend` | Case worker or propagation from parent Stage | Active | Suspended | `suspend`; MUST propagate to all contained items as `parentSuspend` (Table 8.8). |
| `fault` | Exception / software failure | Active | Failed | `fault`; **MUST NOT propagate** (Table 8.8; Table 8.9 fault rows leave children unchanged). |
| `complete` | Normal completion. For a Stage the Table 8.12 termination criteria MUST be satisfied | Active | Completed | `complete`. If item has a RepetitionRule but **no entry criteria**, repetition is re-evaluated here → new instance if TRUE (Table 8.8). |
| `terminate` | Case worker decision or propagation from parent Stage | Active | Terminated | `terminate`; Stage MUST propagate to all children (as exit/parentTerminate rows of Table 8.9). Repetition-without-entry-criteria re-evaluated here as well (Table 8.8). |
| `exit` | **Exit criterion becomes TRUE**, or parent Stage transitions to Terminated | Available, Active, Enabled, Disabled, Suspended, Failed | Terminated | `exit` (Table 5.31) — the spec distinguishes `exit` (criterion-driven, from any state) from `terminate` (worker-driven, from Active). |
| `resume` | Case worker or propagation from parent Stage | Suspended | Active | `resume`; Stage MUST propagate (children return to pre-suspend state, Table 8.9 note 2). |
| `re-activated` | System/admin/case worker after failure resolved | Failed | Active | `reactivate` (Table 5.31). |
| `re-enable` | Case worker decision | Disabled | Enabled | `reenable`; RequiredRule re-evaluated here if FALSE (Table 8.8). |
| `parent suspend` | Parent Stage transitions to Suspended | Available, Active, Enabled, Disabled | Suspended | `parentSuspend`. |
| `parent resume` | Parent Stage leaves Suspended | Suspended | Available / Active / Enabled / Disabled (state before suspension) | `parentResume`. |

Suppression of propagation (Table 8.9): children in terminal/semi-terminal states
(Completed, Terminated, Failed) are **not** re-transitioned by parent
suspend/resume/complete/exit — only parent *fault* and parent *suspend* rows keep Failed
children unchanged; parent complete/exit leave Completed children Completed. I.e.
terminal/semi-terminal child states are absorbing under all parent transitions.

### 2.2 Milestone (§8.4.3, Table 8.11)

| Transition | Event / trigger | From | To | Emits / effects |
|---|---|---|---|---|
| `create` | Parent Stage becomes Active | Ø | Available | `create`. RepetitionRule and RequiredRule MUST be evaluated here (Table 8.11). |
| `occur` | **One of** the achieving sentries (entry criteria) is satisfied | Available | Completed | `occur` — "Milestone achieved". RepetitionRule re-fires per §8.6.4 (milestones repeat like other items when their entry criterion has an OnPart). |
| `suspend` | Case worker or parent propagation | Available | Suspended | `suspend`. |
| `resume` | Case worker or parent propagation | Suspended | Available | `resume` (Table 5.31: EventListener/Milestone go back to **Available**, not Active). |
| `terminate` | Case worker or parent propagation | Available | Terminated | `terminate`. |
| `parent terminate` | Parent Stage transitions to Terminated | Available, Suspended | Terminated | `parentTerminate` is listed as the propagation row in Table 8.11; the OnPart-observable event for *other* items watching this milestone is `exit`/`terminate` (Table 8.9 right columns, `parent terminate`). |

Milestones cannot be started, completed manually, disabled, or faulted.

### 2.3 EventListener (§8.4.3, Table 8.11)

| Transition | Event / trigger | From | To | Emits / effects |
|---|---|---|---|---|
| `create` | Parent Stage becomes Active | Ø | Available | `create`. No rule evaluation (no rules allowed on EventListeners, Table 5.51). |
| `occur` | The listened-for event occurs (timer elapses; case worker raises a UserEvent) | Available | Completed | `occur` — event is consumed. |
| `suspend` | Case worker or parent propagation | Available | Suspended | `suspend`. |
| `resume` | Case worker or parent propagation | Suspended | Available | `resume`. |
| `terminate` | Case worker or parent propagation | Available | Terminated | `terminate` — case worker "not interested anymore" in the event. |
| `parent terminate` | Parent Stage → Terminated | Available, Suspended | Terminated | as for Milestone above. |

### 2.4 Case (§8.4.1, Table 8.6)

| Transition | Event / trigger | From | To | Emits / effects |
|---|---|---|---|---|
| `create` | Case instantiated | Ø | Active | `create` (casePlanModel form of Table 5.31). Outermost Stage skips Available → Active; its children are created. |
| `suspend` | Case worker decision | Active | Suspended | `suspend`; propagates to outermost Stage, then down to all items (as parentSuspend). |
| `terminate` | Case worker decision **or exit criterion on the casePlanModel** | Active | Terminated | `terminate`; propagates down (children exit). |
| `complete` | Automatic when all required Milestones/Stages/Tasks are in terminal (Closed, Terminated) or semi-terminal (Completed, Disabled, Failed) state and no Active Stage/Task remains | Active | Completed | `complete`. No human action required by the spec text (engines may also expose manual complete; see §8). |
| `fault` | Outermost Stage reaches Failed | Active | Failed | `fault`. |
| `re-activate` | Case worker/administrator | Completed, Terminated, Failed, Suspended | Active | `reactivate` (Table 5.31 casePlanModel form). Note: the spec allows re-activation even from Terminated here. |
| `close` | System/admin/case worker when no further work allowed | Completed, Terminated, Failed, Suspended | Closed | `close`. Terminal; caseFileModel becomes read-only. |

Case-level entry criteria on the outermost stage are forbidden (§8.4.1); exit criteria
on the casePlanModel ARE allowed and terminate the case (Table 5.34 Stage attributes).

---

## 3. CaseFileItem transitions (§8.3, Tables 8.1/8.2; enumeration Table 5.29)

The `CaseFileItemTransition` enumeration (Table 5.29; XSD `CaseFileItemTransition`) has
**8** values — the four base transitions plus four "children/reference" effects:

| Transition | From → To (Table 8.2) | Description (Table 5.29 / Table 8.2) |
|---|---|---|
| `create` | Ø → Available | CaseFileItem instance created. |
| `update` | Available → Available | A property is updated. |
| `replace` | Available → Available | Content replaced. |
| `delete` | Available → Discarded | Terminal state. |
| `addChild` | Available → Available | A child CaseFileItem added to `children` (state unchanged). |
| `removeChild` | Available → Available | A child removed from `children`. |
| `addReference` | Available → Available | Entry added to `targetRefs`. |
| `removeReference` | Available → Available | Entry removed from `targetRefs`. |

How OnParts fire them: a `CaseFileItemOnPart` (Table 5.28) carries
`standardEvent: CaseFileItemTransition` + `sourceRef: CaseFileItem[1]`; "If the associated
CaseFileItem is undergoing the state transition as specified by standardEvent, the OnPart
MUST occur (in run-time)". Task output parameters bound to CaseFileItems (Table 5.42
`bindingRef`) produce these transitions as an observable side effect of Task execution
(§8.3: "A Task instance output MAY have an effect on CaseFileItem instances specified as
output CaseParameters").

Navigation operations (getCaseFileItemInstance etc.) are listed in Table 8.3 but carry no
transition semantics.

---

## 4. Sentry semantics (§5.4.6, §8.5)

- A Sentry = zero or more **OnParts** (`CaseFileItemOnPart` / `PlanItemOnPart`) + zero or
  one **IfPart** (a boolean Expression over the CaseFile). A Sentry MUST have an IfPart or
  at least one OnPart (§5.4.6, Table 5.26).
- **OnPart occurrence**: an OnPart "occurs" when its source (PlanItem or CaseFileItem)
  undergoes the transition named by `standardEvent` (§8.5, Table 5.28/5.30). Each OnPart
  occurrence is what accumulates: an OnPart is *satisfied* once it has occurred.
- **Sentry satisfied** iff (§8.5): all OnParts satisfied AND IfPart TRUE; or all OnParts
  satisfied AND no IfPart; or IfPart TRUE AND no OnParts.
- **IfPart evaluation timing**: sentries are evaluated "when events arrive to the system or
  when events are generated by the system" (§8.5). For OnPart-less sentries the IfPart is
  evaluated on **every CaseFileItem event** (§8.5 — because IfPart expressions are based on
  CaseFileItem properties). For sentries with OnParts the IfPart is evaluated when the last
  OnPart occurs (spec phrasing: satisfaction requires all OnParts occurred AND IfPart TRUE;
  the only well-defined evaluation point is the final OnPart occurrence). The exact
  behavior when the IfPart then evaluates FALSE (reset vs. re-check on later CFI events)
  is **UNVERIFIED** — spec is silent; see §8 below. *Engine choice:* OnPart-less sentries
  evaluate their IfPart on every quiescence pass (a superset of "every CaseFileItem
  event" that also covers case start); an IfPart whose FEEL result is null (e.g. a path
  into case file data that does not exist yet) counts as FALSE.
- **Arming windows** (§8.5): entry-criterion sentries are "ready for evaluation" only while
  the owning item is `Available`; exit-criterion sentries only while the CasePlanModel /
  Stage / Task is `Active`. A single event may satisfy multiple sentries.
- **Multiple criteria**: if a plan item has multiple entry criteria, only **one** needs to
  fire (§8.5); same for multiple exit criteria. (Camunda's doc says a milestone occurs when
  "all entry criteria are fulfilled" — that is Camunda-specific wording; the spec text is
  one-of: "When multiple entry criteria (sentries) are used only one is required".)
- **One-shot vs re-arming**: a criterion that fires causes the owning item to leave the
  state in which the sentry is armed (Available → Enabled/Active/Completed; Active →
  Terminated), so a *criterion* is effectively one-shot per instance lifetime. Repetition
  is the sanctioned re-arm mechanism: a **new instance** is created with fresh sentries
  (§8.6.4). What is spec-verbatim: entry sentries only fire in Available, exit sentries
  only in Active. Whether an OnPart occurrence *inside* the armed window persists if the
  criterion does not immediately complete (e.g. multi-OnPart sentry where parts arrive one
  at a time) — yes, that is exactly the accumulation model above. **UNVERIFIED** residue:
  whether partially-satisfied OnParts are ever reset (spec never resets them).
- **Criterion → Sentry wiring** (§5.4.5.1, Table 5.25): Entry/ExitCriterion are separate
  model elements holding `sentryRef: Sentry[0..1]`; they must reference sentries contained
  by the same Stage/PlanFragment that contains the plan item (XSD: `tCriterion.sentryRef`,
  `planItem/entryCriterion|exitCriterion` child elements).
- `PlanItemOnPart.exitCriterionRef` (Table 5.30): an OnPart may reference an ExitCriterion
  of its sourceRef plan item, forcing the OnPart to occur when the source item terminates
  *via that specific criterion*; then `standardEvent` MUST be `exit`.

---

## 5. Case completion semantics (§8.4.1, §8.6.1–8.6.3, Tables 8.5/8.6/8.12)

- **Stage completion (Table 8.12)** — a Stage MAY complete when:
  - `autoComplete = true`: no Active children AND all *required* (RequiredRule TRUE)
    children in {Disabled, Completed, Terminated, Failed}.
  - `autoComplete = false`: no Active children AND ((all children in {Disabled, Completed,
    Terminated, Failed} AND no DiscretionaryItems) OR (manual completion AND all required
    children in {Disabled, Completed, Terminated, Failed})).
  - Intent (§8.6.1): a Stage SHOULD complete when the user has no option to do further
    planning or work in it.
- **RequiredRule** (§8.6.3): if TRUE for a child Milestone/Stage/Task, the parent Stage
  MUST NOT complete unless that child is in {Completed, Terminated, Failed, Disabled}.
  Default when absent: **FALSE** (Table 5.51). Evaluated at `create` (to Available), value
  maintained; re-evaluated at `enable`/`re-enable` if currently FALSE.
- **Case completion**: the Case's `complete` transition (Table 8.6) fires when all required
  Milestone/Stage/Task instances of the outermost Stage reached terminal/semi-terminal
  states and nothing is Active — i.e. case-plan completion = outermost-Stage completion
  (Table 8.5 `Completed` row) plus propagation to the Case state.
- **Case exit criteria**: only the casePlanModel Stage may carry exit criteria directly
  (Table 5.34); a satisfied case-level exit criterion terminates the Case (Terminated).
- **End-state differences**:
  - `Completed` — normal, automatic completion; semi-terminal for the Case (reactivatable
    via planning / `reactivate`).
  - `Terminated` — exit criteria or worker decision (propagated as child `exit`); terminal.
  - `Failed` — exception/software failure; semi-terminal (`reactivate` → Active). Does NOT
    propagate to children (Table 8.8/8.9).
  - `Closed` — administrative seal; read-only case file; only reachable from
    {Completed, Terminated, Failed, Suspended}; the only state that is terminal for the
    Case and unavailable to inner plan items.

---

## 6. Milestone achievement (§8.4.3, Tables 8.10/8.11)

- A Milestone is "achieved" when **one of** its achieving sentries (entry criteria) is
  satisfied → transition `occur`: Available → Completed (Table 8.11). There is no
  intermediate "InProgress" state — the question "Available → InProgress?" resolves to:
  **no such state exists in CMMN 1.1**; the only forward path is
  Available → Completed (`occur`).
- Waiting states: Available (before) and Suspended (paused); Terminated (worker/parent
  kill) is the only other exit.
- Milestones can be `required` (block stage completion until Completed/Terminated/Failed/
  Disabled — §8.6.3) and `repeatable` (§8.6.4), but never manually activated and never
  exitable by their own exit criteria (Tables 5.24, 5.51).
- Other items observe milestones via `occur` OnParts (Table 5.31 lists `occur` for
  EventListener *and* Milestone: Available → Completed).

---

## 7. Rust implementation recommendations

Enums (PascalCase, derived 1:1 from verified spec terms; XSD-verified value sets):

```rust
/// Plan item instance states — spec Table 8.4 (8 of the 9 shared states).
/// `Closed` is deliberately excluded: it exists only for the Case/outermost Stage.
enum PlanItemState {
    Available,
    Enabled,
    Active,
    Suspended,
    Disabled,
    Failed,      // semi-terminal
    Completed,   // terminal for plan items
    Terminated,  // terminal for plan items
}

/// Case instance states — spec Table 8.5. (Completed is semi-terminal!)
enum CaseState {
    Active,
    Suspended,
    Completed,
    Failed,
    Terminated,
    Closed,
}

/// CaseFileItem states — spec Table 8.1. Consider modeling "not yet created"
/// as Option<CaseFileItemState> or a separate marker, since the spec uses Ø
/// (no state) as the source of `create`, not a state.
enum CaseFileItemState {
    Available,
    Discarded,
}

/// "Standard events" for PlanItemOnPart — spec Table 5.31 / XSD PlanItemTransition.
/// 17 values, complete. These are ALSO the engine-internal transition labels.
enum PlanItemStandardEvent {
    Close,          // casePlanModel only: {Completed,Terminated,Failed,Suspended} -> Closed
    Complete,       // casePlanModel/Stage/Task: Active -> Completed
    Create,         // Ø -> Available (items) / Ø -> Active (casePlanModel)
    Disable,        // Stage/Task: Enabled -> Disabled
    Enable,         // Stage/Task: Available -> Enabled
    Exit,           // Stage/Task: any of {Available,Enabled,Disabled,Active,Failed,Suspended} -> Terminated
    Fault,          // Stage/Task: Active -> Failed
    ManualStart,    // Stage/Task: Enabled -> Active
    Occur,          // EventListener/Milestone: Available -> Completed
    ParentResume,   // Stage/Task: Suspended -> pre-suspend state
    ParentSuspend,  // Stage/Task: {Available,Enabled,Disabled,Active} -> Suspended
    Reactivate,     // casePlanModel: -> Active; plan item: Failed -> Active
    Reenable,       // Stage/Task: Disabled -> Enabled
    Resume,         // Stage/Task: Suspended -> Active; EventListener/Milestone: Suspended -> Available
    Start,          // Stage/Task: Available -> Active
    Suspend,        // casePlanModel/Stage/Task: Active -> Suspended; EvListener/Milestone: Available -> Suspended
    Terminate,      // casePlanModel/Stage/Task: Active -> Terminated; EvListener/Milestone: Available -> Terminated
}

/// CaseFileItemOnPart standard events — spec Table 5.29 / XSD CaseFileItemTransition.
/// 8 values, complete.
enum CaseFileItemTransition {
    Create,
    Update,
    Replace,
    Delete,
    AddChild,
    RemoveChild,
    AddReference,
    RemoveReference,
}
```

Additional engine-design notes from the verified text:
- Keep `enable` vs `start` as **one decision point**: on entry-sentry satisfaction in
  Available, evaluate the ManualActivationRule → `Enable` or `Start` (§8.6.2). Store rule
  results ("SHOULD be maintained for the rest of the life") on the instance, since
  re-evaluation is only mandated in narrow cases (Table 8.8).
- Model Table 8.9 (top-down propagation) as a pure function `(parent_from, parent_to,
  child_state) -> child_state` — it is total and explicit in the spec, including the
  absorbing behavior of terminal/semi-terminal child states and the "return to
  pre-suspend state" rule (note 2).
- Missing entry criterion = TRUE (Table 8.7): a plan item with no entry criteria in an
  Active stage must fire its entry decision immediately at `create`. For a Milestone the
  entry decision is `occur` (no ManualActivationRule, Table 5.51); EventListeners have
  no entry criteria by definition and occur only via their event.
- Default rules (Table 5.51): ManualActivationRule default **TRUE** (spec-literal: without
  a rule the item goes to `Enabled` and waits for a human; note engine divergence in §8),
  RequiredRule default FALSE, RepetitionRule default FALSE.
- Repetition (§8.6.4): evaluate at create (first evaluation discarded); on entry-criterion
  satisfaction *with an OnPart* (re-fire = new instance); and, for items with repetition
  but NO entry criteria, on `complete` **and** `terminate` (Table 8.8 complete/terminate
  rows).
- Non-blocking Tasks (`isBlocking = false`, Table 5.39) complete immediately upon
  instantiation and MUST NOT have exit criteria (Table 5.24) — worth an M1 shortcut in the
  Task state machine.

## 8. Contradictions with our DESIGN.md assumptions & UNVERIFIED items

### 8.1 DESIGN.md assumption check

| DESIGN.md assumption | Verdict |
|---|---|
| "entry/exit criteria are Criterion elements referencing sentries" | ✅ CONFIRMED (Table 5.25 `sentryRef`; XSD `tCriterion`/`entryCriterion`/`exitCriterion`). Keep our model. |
| OnPart standard events = {Start, Complete, Occur, Suspend, Resume, ParentTerminate, ParentComplete, Terminate, Fault} | ❌ **WRONG / incomplete.** The actual `PlanItemTransition` enum (Table 5.31, XSD) has **17** values: Close, Complete, Create, Disable, Enable, Exit, Fault, ManualStart, Occur, ParentResume, ParentSuspend, Reactivate, Reenable, Resume, Start, Suspend, Terminate. `ParentTerminate` and `ParentComplete` **do not exist** — downward termination propagation is observed as `exit`/`terminate`, and the only parent-prefixed events are `parentSuspend`/`parentResume`. |
| CaseFileItemTransition = {Create, Update, Delete, Replace} | ⚠️ **INCOMPLETE.** Four more: `AddChild`, `RemoveChild`, `AddReference`, `RemoveReference` (Table 5.29; Table 8.2). |
| M1 case lifecycle "Active → (Completed \| Terminated \| Suspended)" | ⚠️ Missing `Failed` and `Closed`; and `Completed` is semi-terminal (`reactivate`/`close` leave it), `Suspended` is not an end state at all. |

### 8.2 UNVERIFIED / engine-divergent points (implement with an explicit decision)

1. **OnPart reset after failed IfPart.** If all OnParts occurred but the IfPart evaluates
   FALSE, the spec does not say whether the occurrences are remembered for later CaseFile
   changes. Spec text supports "occurrences persist" but never addresses the reset.
   Flowable remembers satisfied parts; treat the strict spec reading (persist, and
   re-evaluate the IfPart on subsequent relevant events) as our default. **UNVERIFIED**.
2. **Sentry arming vs. buffering.** §8.5 says entry sentries are "ready for evaluation"
   only in Available — i.e. OnPart occurrences while disarmed are ignored (no buffering).
   Engines differ subtly here (Camunda/Flowable buffer some events). We implement
   spec-literal (ignore while disarmed). **Spec-verified; engine variance noted.**
3. **Automatic case completion.** Table 8.6 `complete` reads as fully automatic
   (transition "when all required instances have reached..."); Camunda additionally
   requires/exposes a manual `completeCaseInstance` call in some modes. Spec-literal:
   automatic. **Verified by text; cross-engine behavior differs.**
4. **ManualActivationRule default.** Table 5.51 says default TRUE (→ items without a MAR
   land in `Enabled` and need a human start); Camunda's lifecycle example follows the spec
   (task without conditions reaches `ENABLED`). Some engines reportedly auto-activate
   instead — we did not retrieve Flowable's rule-evaluation source to confirm, so the
   deviation itself is **UNVERIFIED**; the spec default (TRUE) is verified. Implement spec-literal: **default TRUE**. Flag: most sample models in the
   wild expect auto-activation, so our XML/JSON importers should make this visible in
   validation warnings.
5. **Milestone `reactivate`.** Table 5.31 lists `reactivate` generically ("PlanItem ...
   from Failed to Active"), but Table 8.9 shows `fault` never moves a Milestone/EventListener
   to Failed and Table 8.11 has no re-activate row for them — treat `reactivate` as
   Stage/Task/casePlanModel-only. **Interpretation, spec-silent on the edge case.**
6. **edibleexcuse blog** on sentries could not be retrieved (site unreachable during
   research); sentry semantics were instead verified from the spec text itself and
   cross-read against Camunda's "Entry and Exit Criteria" / "Sentries" reference pages'
   lifecycle content.
7. **Timer arming anchor.** Table 8.11 creates an EventListener instance when the
   enclosing Stage becomes `Active`. This engine instantiates the whole containment
   tree at case start (DESIGN.md), so a Timer listener is treated as *armed* only
   while its instance is `Available` **and** every ancestor stage instance is
   `Active`; its clock starts at the later of the instance's own most recent entry
   into `Available` (`created_at`, or the last `PlanItemResumed` history timestamp)
   and the ancestors' `started_at`. **Rule documented in DESIGN.md; derived from the
   spec's create row.**
8. **Timers across suspension.** The spec has no provision for what suspension does
   to a timer that is "waiting for the event to occur" (Table 8.10). Engine rule
   (documented in DESIGN.md): a `Suspended` listener is not armed, and every
   `resume`/`parentResume` back into `Available` restarts the **full duration** —
   no countdown is carried across suspensions, keeping deadlines replayable.
   **UNVERIFIED (spec-silent); our documented rule.**
9. **Timer fire timestamp.** `CaseAction::TimerFired` validates `at ≥ derived
   deadline`; a fire injected with an `at` before the deadline is rejected
   (`TimerError::NotDue`). Timers fire at the caller's `at`, not at a wall-clock
   the engine tracks. **Caller-driven engine design (DESIGN.md); spec-silent.**

---

## Source register (retrieved 2026-09-05)

| Source | Method | Status |
|---|---|---|
| CMMN 1.1 formal spec PDF (`formal/2016-06-01`), https://www.omg.org/spec/CMMN/1.1/PDF | `curl` → `/tmp/opencode/cmmn/cmmn11.pdf` → `pdftotext -layout` | ✅ primary; Ch. 8 fully extracted (PDF's embedded metadata title is mislabeled by OMG as "Business Motivation Model"; content is CMMN 1.1, 144 pp.) |
| CMMN 1.1 XSD, https://www.omg.org/spec/CMMN/20151109/CMMN11.xsd + CMMN11CaseModel.xsd | `curl` → `/tmp/opencode/cmmn/` | ✅ primary; enums `CaseFileItemTransition` (8), `PlanItemTransition` (17) verified byte-for-byte |
| Camunda 7 docs, "Plan Item Lifecycles" (docs.camunda.org/manual/7.24/reference/cmmn11/concepts/lifecycle/) | webfetch | ✅ secondary cross-check (case/task/stage/milestone lifecycles match) |
| Flowable engine, `PlanItemInstanceState.java` (raw.githubusercontent.com/flowable/flowable-engine) | curl | ✅ secondary cross-check (8 spec states named "according to the CMMN spec") |
| Wikipedia "CMMN" | webfetch | ⚠️ EN article is a stub — no lifecycle tables; not usable as cross-check |
| edibleexcuse.com sentry articles | curl/webfetch | ❌ unreachable; skipped |
