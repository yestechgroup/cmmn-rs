# cmmn-rs

A CMMN 1.1 case management engine in Rust: **domain metamodel + event-driven runtime**, with JSON as the canonical interchange format.

CMMN (Case Management Model and Notation, OMG formal/2016-06-01) models unpredictable, knowledge-intensive work — adaptive cases — as opposed to BPMN's predictable processes.

## Crates

| Crate         | Purpose |
|---------------|---------|
| `cmmn-core`   | Canonical IR: case definitions, case file model, FEEL expressions, runtime instances, spec-grounded state machines, case events |
| `cmmn-json`   | JSON serialization boundary: parse + validate + rehydrate case definitions |
| `cmmn-engine` | Event-driven engine: `CaseAction` dispatch, sentry evaluation, quiescence loop, auto-completion |

## Architecture

```
JSON case definition → cmmn-json (parse/validate/rehydrate)
                            ↓
                      CaseDefinition            cmmn-core::definition
                            ↓ instantiate
                      CaseInstance + CaseEvent stream   cmmn-core::runtime/event
                            ↓
                      CaseEngine::apply(case, action) → Vec<CaseEvent>
                      (sentries → state transitions → cascades, until quiescent)
```

Key decisions (rationale in [DESIGN.md](DESIGN.md), semantics in [docs/spec-notes.md](docs/spec-notes.md)):

- **Definition/instance split** — multiple concurrent occurrences of one plan item definition
- **Enums over inheritance** — `PlanItemKind::{Task, Stage, Milestone, EventListener}`
- **Flat graph storage** — `IndexMap` of plan items + sentries; stages reference children by ID
- **Expressions are data, not closures** — FEEL source parsed via [dsntk](https://github.com/DecisionToolkit/dsntk) at load time; serializable, inspectable
- **Event-sourced runtime** — state is a projection of the event history; state changes only via guarded `transition()` calls implementing the spec's transition tables
- **Sentries drive everything** — on-part accumulation + FEEL if-parts; entry/exit criteria enable, occur, and terminate plan items as the case file evolves

## Status (M1 — vertical slice)

Working end-to-end: parse a JSON case definition → start a case → drive it through human actions and case-file updates → sentries fire → stages/tasks/milestones transition per the CMMN 1.1 tables → case completes. See `crates/cmmn-engine/tests/trust_onboarding_e2e.rs` and the trust-onboarding fixture in `crates/cmmn-json/fixtures/`.

Deferred to M2+: discretionary planning, repetition/required/manual-activation rules, parameter mapping, DMN decision tasks, timers, `cmmn-cli`, CMMN 1.1 XML import, persistence backends.

## Usage

```rust
use cmmn_engine::{CaseEngine, CaseAction};

let model = cmmn_json::deserialize_case_definition(json_str)?;
let engine = CaseEngine::new(model)?;
let (mut case, events) = engine.start(case_id, now)?;
let events = engine.apply(&mut case, CaseAction::CaseFileUpdate(item_id, Some(data)), now)?;
```

## Development

```sh
cargo test --workspace        # 126 tests
cargo clippy --workspace --all-targets
cargo fmt
```
