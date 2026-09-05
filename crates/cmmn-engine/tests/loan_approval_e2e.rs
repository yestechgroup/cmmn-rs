//! End-to-end (M2d): the loan-approval composition fixture driven through
//! the engine with a mock decision executor.
//!
//! Proves the composition seam end to end: the DecisionTask instance is
//! started by the case worker, the executor is invoked with the mapped,
//! transformed inputs, its output is written back to the case file as a
//! `create` (output mapping), the task completes, and the completion fires
//! the downstream sentry that achieves the milestone — all within the one
//! `apply` that starts the task.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use chrono::{DateTime, TimeZone, Utc};
use cmmn_core::definition::TaskCompositionKind;
use cmmn_core::event::CaseEvent;
use cmmn_core::ids::{CaseFileItemId, CaseId, PlanItemDefinitionId, PlanItemInstanceId, SentryId};
use cmmn_core::runtime::{CaseInstance, CaseState, PlanItemState};
use cmmn_engine::{
    CaseAction, CaseEngine, ParameterValue, TaskExecutionError, TaskExecutor, TaskRequest,
    TaskResult,
};
use serde_json::{Value, json};

const FIXTURE: &str = include_str!("../../cmmn-json/fixtures/loan-approval.case.json");

/// Records every request it receives and answers each with the same scripted
/// result (or error).
#[derive(Debug)]
struct ScriptedExecutor {
    requests: Mutex<Vec<TaskRequest>>,
    answer: Result<TaskResult, TaskExecutionError>,
}

impl ScriptedExecutor {
    fn answering(answer: Result<TaskResult, TaskExecutionError>) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            answer,
        }
    }

    fn calls(&self) -> Vec<TaskRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl TaskExecutor for ScriptedExecutor {
    fn execute(&self, request: &TaskRequest) -> Result<TaskResult, TaskExecutionError> {
        self.requests.lock().unwrap().push(request.clone());
        self.answer.clone()
    }
}

fn engine(executor: Arc<ScriptedExecutor>) -> CaseEngine {
    CaseEngine::new(cmmn_json::deserialize_case_definition(FIXTURE).unwrap())
        .unwrap()
        .with_task_executor(TaskCompositionKind::Decision, executor)
}

fn t(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 5, 15, minute, 0).unwrap()
}

fn def(name: &str) -> PlanItemDefinitionId {
    PlanItemDefinitionId::new(name)
}

fn id_of(case: &CaseInstance, name: &str) -> PlanItemInstanceId {
    CaseEngine::find_instance(case, &def(name)).unwrap()
}

fn state_of(case: &CaseInstance, name: &str) -> PlanItemState {
    case.plan_item(&id_of(case, name)).unwrap().state()
}

fn cfi_value(case: &CaseInstance, name: &str) -> Option<Value> {
    case.case_file
        .item(&CaseFileItemId::new(name))
        .and_then(|item| item.value.clone())
}

#[test]
fn decision_task_executes_with_mapped_inputs_and_completes_the_case() {
    // The decision always approves.
    let executor = Arc::new(ScriptedExecutor::answering(Ok(TaskResult {
        completed: true,
        outputs: vec![ParameterValue::new(
            "result",
            json!({"verdict": "APPROVED", "confidence": 0.95}),
        )],
    })));
    let engine = engine(executor.clone());

    let (mut case, _) = engine.start(CaseId::new("loan_case_1"), t(0)).unwrap();
    assert_eq!(state_of(&case, "decide"), PlanItemState::Enabled);
    assert_eq!(
        state_of(&case, "decision_recorded"),
        PlanItemState::Available
    );
    assert!(executor.calls().is_empty());

    engine
        .apply(
            &mut case,
            CaseAction::CaseFileCreate(
                CaseFileItemId::new("application"),
                Some(json!({"amount": 25000})),
            ),
            t(1),
        )
        .unwrap();

    let decide_id = id_of(&case, "decide");
    let events = engine
        .apply(&mut case, CaseAction::Start(decide_id), t(2))
        .unwrap();

    // The executor saw exactly one request, with the mapped inputs: the raw
    // application content under `application` and the FEEL-transformed
    // amount under `amount` (transformation `value.amount`).
    let calls = executor.calls();
    assert_eq!(calls.len(), 1);
    let request = &calls[0];
    assert_eq!(request.kind, TaskCompositionKind::Decision);
    assert_eq!(request.reference.as_deref(), Some("eligibility_check"));
    assert!(request.is_blocking);
    assert_eq!(request.definition_id, def("decide"));
    assert_eq!(request.inputs.len(), 2);
    assert_eq!(request.inputs[0].parameter, "application");
    assert_eq!(request.inputs[0].value, Some(json!({"amount": 25000})));
    assert_eq!(request.inputs[1].parameter, "amount");
    assert_eq!(request.inputs[1].value, Some(json!(25000)));

    // The invocation happened inside the same apply that started the task:
    // its output was mapped into the case file (created — the approval item
    // was still in Ø), the task completed, and the completion satisfied the
    // milestone's entry sentry, achieving the milestone.
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::CaseFileTransition { definition, transition: cmmn_core::definition::CaseFileItemTransition::Create, .. }
            if *definition == CaseFileItemId::new("approval"))));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemCompleted { definition, .. } if *definition == def("decide"))));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::SentrySatisfied { sentry, plan_item, .. }
            if *sentry == SentryId::new("sentry_decision_completed")
                && *plan_item == def("decision_recorded"))));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemOccurred { definition, .. }
            if *definition == def("decision_recorded"))));

    assert_eq!(
        cfi_value(&case, "approval"),
        Some(json!({"verdict": "APPROVED", "confidence": 0.95}))
    );
    assert_eq!(state_of(&case, "decide"), PlanItemState::Completed);
    assert_eq!(
        state_of(&case, "decision_recorded"),
        PlanItemState::Completed
    );
    // With every child settled, the auto-complete root completes the case in
    // the same apply.
    assert_eq!(case.state(), CaseState::Completed);

    // The executor is invoked exactly once per activation: re-applying a
    // no-op action does not re-invoke it.
    engine
        .apply(
            &mut case,
            CaseAction::CaseFileUpdate(
                CaseFileItemId::new("application"),
                Some(json!({"amount": 25000})),
            ),
            t(3),
        )
        .unwrap();
    assert_eq!(executor.calls().len(), 1);
    assert_eq!(case.state(), CaseState::Completed);
}

#[test]
fn in_flight_execution_leaves_the_blocking_task_active_and_is_not_repeated() {
    // An executor that launches the invocation but does not finish it: the
    // task instance stays `Active` (blocking), no error is raised, and later
    // applies do not re-invoke the executor. Under M2d the caller supervises
    // such in-flight invocations and completes the instance explicitly once
    // the external behavior finished (CaseAction::Complete).
    let executor = Arc::new(ScriptedExecutor::answering(Ok(TaskResult {
        completed: false,
        outputs: Vec::new(),
    })));
    let engine = engine(executor.clone());

    let (mut case, _) = engine.start(CaseId::new("loan_case_2"), t(0)).unwrap();
    engine
        .apply(
            &mut case,
            CaseAction::CaseFileCreate(
                CaseFileItemId::new("application"),
                Some(json!({"amount": 25000})),
            ),
            t(1),
        )
        .unwrap();
    let decide_id = id_of(&case, "decide");
    let events = engine
        .apply(&mut case, CaseAction::Start(decide_id), t(2))
        .unwrap();
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemStarted { definition, .. } if *definition == def("decide"))));
    assert!(!events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemCompleted { definition, .. } if *definition == def("decide"))));
    assert_eq!(executor.calls().len(), 1);
    assert_eq!(state_of(&case, "decide"), PlanItemState::Active);
    assert_eq!(cfi_value(&case, "approval"), None);

    // The blocking task keeps the case from completing; unrelated applies
    // do not re-invoke the executor (replay-safe single invocation).
    engine
        .apply(
            &mut case,
            CaseAction::CaseFileUpdate(
                CaseFileItemId::new("application"),
                Some(json!({"amount": 30000})),
            ),
            t(3),
        )
        .unwrap();
    assert_eq!(executor.calls().len(), 1);
    assert_eq!(case.state(), CaseState::Active);
    assert_eq!(state_of(&case, "decide"), PlanItemState::Active);

    // External completion arrives as an ordinary worker `complete` (the M2d
    // supervision hand-off; the mapped output of the real result never
    // arrives, so the approval item stays uncreated). The completion is a
    // standard event like any other: it satisfies the milestone's entry
    // sentry, which achieves the milestone.
    let decide_id = id_of(&case, "decide");
    let events = engine
        .apply(&mut case, CaseAction::Complete(decide_id), t(4))
        .unwrap();
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemCompleted { definition, .. } if *definition == def("decide"))));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemOccurred { definition, .. }
            if *definition == def("decision_recorded"))));
    assert_eq!(executor.calls().len(), 1);
    assert_eq!(state_of(&case, "decide"), PlanItemState::Completed);
    assert_eq!(
        state_of(&case, "decision_recorded"),
        PlanItemState::Completed
    );
    assert_eq!(cfi_value(&case, "approval"), None);
}

#[test]
fn executor_failure_faults_the_task_and_the_case_continues() {
    let executor = Arc::new(ScriptedExecutor::answering(Err(
        TaskExecutionError::Failed("decision service unreachable".to_owned()),
    )));
    let engine = engine(executor.clone());
    let mut tick = 0u32;

    let (mut case, _) = engine
        .start(CaseId::new("loan_case_3"), tick_value(&mut tick))
        .unwrap();
    engine
        .apply(
            &mut case,
            CaseAction::CaseFileCreate(
                CaseFileItemId::new("application"),
                Some(json!({"amount": 25000})),
            ),
            tick_value(&mut tick),
        )
        .unwrap();
    let decide_id = id_of(&case, "decide");
    let events = engine
        .apply(
            &mut case,
            CaseAction::Start(decide_id),
            tick_value(&mut tick),
        )
        .unwrap();
    // Table 8.8 `fault`: Active → Failed, never propagating. The task
    // faults, no output was written, and the executor was invoked once.
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemFaulted { definition, .. } if *definition == def("decide"))));
    assert_eq!(state_of(&case, "decide"), PlanItemState::Failed);
    assert_eq!(cfi_value(&case, "approval"), None);
    assert_eq!(executor.calls().len(), 1);

    // The never-achieved milestone stays Available: `fault` never
    // propagates. The faulted task is settled, and the milestone is not
    // required, so the auto-complete case plan completes — the ordinary
    // abandonment of non-required dormant items (RequiredRule, §8.6.3).
    assert_eq!(
        state_of(&case, "decision_recorded"),
        PlanItemState::Available
    );
    assert_eq!(case.state(), CaseState::Completed);
}

#[test]
fn starting_a_composition_task_without_an_executor_is_an_error() {
    // No executor registered at all: activating the DecisionTask fails
    // loudly instead of silently hanging (documented engine behavior).
    let engine = CaseEngine::new(cmmn_json::deserialize_case_definition(FIXTURE).unwrap()).unwrap();
    let mut tick = 0u32;
    let (mut case, _) = engine
        .start(CaseId::new("loan_case_4"), tick_value(&mut tick))
        .unwrap();
    engine
        .apply(
            &mut case,
            CaseAction::CaseFileCreate(
                CaseFileItemId::new("application"),
                Some(json!({"amount": 25000})),
            ),
            tick_value(&mut tick),
        )
        .unwrap();
    let decide_id = id_of(&case, "decide");
    let error = engine
        .apply(
            &mut case,
            CaseAction::Start(decide_id),
            tick_value(&mut tick),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        cmmn_engine::EngineError::UnsupportedTask {
            kind: TaskCompositionKind::Decision,
            ..
        }
    ));
}

fn tick_value(tick: &mut u32) -> DateTime<Utc> {
    *tick += 1;
    t(*tick)
}
