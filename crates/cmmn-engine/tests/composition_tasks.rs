//! Engine-level M2d composition-task coverage beyond the fixture E2E:
//! Process/Case task kinds, auto-activation at case start, output mapping
//! update semantics, mapping failures, output transformations, and engine
//! construction validation.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::{Arc, Mutex};

use chrono::{DateTime, TimeZone, Utc};
use cmmn_core::definition::{
    CaseDefinition, CaseFileItemDefinition, CaseFileItemTransition, CaseFileModel, CasePlanModel,
    Criterion, MappingDirection, Multiplicity, ParameterMapping, PlanItemControl,
    PlanItemDefinition, PlanItemKind, PlanItemTransition, Rule, Sentry, StageDefinition,
    TaskComposition, TaskCompositionKind, TaskDefinition, TaskType,
};
use cmmn_core::event::CaseEvent;
use cmmn_core::expression::{Expression, ExpressionLanguage};
use cmmn_core::ids::{
    CaseDefinitionId, CaseFileItemId, CaseId, CriterionId, PlanItemDefinitionId, SentryId,
};
use cmmn_core::runtime::{CaseInstance, CaseState, PlanItemState};
use cmmn_engine::error::{EngineError, TaskMappingError};
use cmmn_engine::{
    CaseAction, CaseEngine, ParameterValue, TaskExecutionError, TaskExecutor, TaskRequest,
    TaskResult,
};
use indexmap::IndexMap;
use serde_json::{Value, json};

/// A scripted executor recording its requests.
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

fn pid(id: &str) -> PlanItemDefinitionId {
    PlanItemDefinitionId::new(id)
}

fn t(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 5, 16, minute, 0).unwrap()
}

fn expr(source: &str) -> Expression {
    Expression::parse(ExpressionLanguage::Feel, source).unwrap()
}

fn mapping(direction: MappingDirection, parameter: &str, cfi: &str) -> ParameterMapping {
    ParameterMapping {
        direction,
        parameter: parameter.to_owned(),
        case_file_item: CaseFileItemId::new(cfi),
        transformation: None,
    }
}

fn composition(
    kind: TaskCompositionKind,
    reference: &str,
    is_blocking: bool,
    mappings: Vec<ParameterMapping>,
) -> TaskComposition {
    match kind {
        TaskCompositionKind::Process => {
            TaskComposition::Process(cmmn_core::definition::ProcessTaskDefinition {
                process_ref: Some(reference.to_owned()),
                is_blocking,
                mappings,
            })
        }
        TaskCompositionKind::Case => {
            TaskComposition::Case(cmmn_core::definition::CaseTaskDefinition {
                case_ref: Some(reference.to_owned()),
                is_blocking,
                mappings,
            })
        }
        TaskCompositionKind::Decision => {
            TaskComposition::Decision(cmmn_core::definition::DecisionTaskDefinition {
                decision_ref: Some(reference.to_owned()),
                is_blocking,
                mappings,
            })
        }
    }
}

/// A plan item definition for a composed task, optionally with a
/// manual-activation rule override (a rule that always evaluates FALSE makes
/// the task auto-start).
fn composed_task(
    id: &str,
    kind: TaskCompositionKind,
    reference: &str,
    mappings: Vec<ParameterMapping>,
    mar: Option<Rule>,
) -> PlanItemDefinition {
    let task_type = match kind {
        TaskCompositionKind::Process => TaskType::Process,
        TaskCompositionKind::Case => TaskType::CaseTask,
        TaskCompositionKind::Decision => TaskType::Decision,
    };
    PlanItemDefinition {
        id: pid(id),
        name: id.to_owned(),
        kind: PlanItemKind::Task(TaskDefinition {
            task_type,
            required_role: None,
            planning_mode: cmmn_core::definition::PlanningMode::None,
            composition: Some(composition(kind, reference, true, mappings)),
        }),
        entry_criteria: Vec::new(),
        exit_criteria: Vec::new(),
        control: mar.map(|manual_activation_rule| PlanItemControl {
            manual_activation_rule: Some(manual_activation_rule),
            required_rule: None,
            repetition_rule: None,
        }),
    }
}

fn root(children: &[&str], auto_complete: bool) -> PlanItemDefinition {
    PlanItemDefinition {
        id: pid("root"),
        name: "Root".to_owned(),
        kind: PlanItemKind::Stage(StageDefinition {
            children: children.iter().map(|child| pid(child)).collect(),
            auto_complete,
        }),
        entry_criteria: Vec::new(),
        exit_criteria: Vec::new(),
        control: None,
    }
}

fn cfi_item(id: &str) -> CaseFileItemDefinition {
    CaseFileItemDefinition {
        id: CaseFileItemId::new(id),
        name: id.to_owned(),
        multiplicity: Multiplicity::ZeroOrOne,
        children: Vec::new(),
        properties: Vec::new(),
    }
}

fn definition(
    plan_items: Vec<PlanItemDefinition>,
    case_file_items: Vec<CaseFileItemDefinition>,
    auto_complete: bool,
) -> CaseDefinition {
    CaseDefinition {
        id: CaseDefinitionId::new("composition_def"),
        name: "Composition".to_owned(),
        case_file_model: CaseFileModel {
            items: case_file_items
                .into_iter()
                .map(|item| (item.id.clone(), item))
                .collect(),
            children: Vec::new(),
        },
        plan_model: CasePlanModel {
            id: pid("root"),
            name: "Root".to_owned(),
            plan_items: plan_items
                .into_iter()
                .map(|item| (item.id.clone(), item))
                .collect(),
            sentries: IndexMap::new(),
            planning_tables: IndexMap::new(),
            discretionary_items: IndexMap::new(),
            applicability_rules: IndexMap::new(),
            auto_complete,
        },
        roles: IndexMap::new(),
    }
}

fn completed_with(outputs: Vec<ParameterValue>) -> Result<TaskResult, TaskExecutionError> {
    Ok(TaskResult {
        completed: true,
        outputs,
    })
}

fn id_of(case: &CaseInstance, name: &str) -> cmmn_core::ids::PlanItemInstanceId {
    CaseEngine::find_instance(case, &pid(name)).unwrap()
}

fn state_of(case: &CaseInstance, name: &str) -> PlanItemState {
    case.plan_item(&id_of(case, name)).unwrap().state()
}

fn value_of(case: &CaseInstance, name: &str) -> Option<Value> {
    case.case_file
        .item(&CaseFileItemId::new(name))
        .and_then(|item| item.value.clone())
}

fn start_task(
    engine: &CaseEngine,
    case: &mut CaseInstance,
    name: &str,
    at: DateTime<Utc>,
) -> Result<Vec<CaseEvent>, EngineError> {
    let id = id_of(case, name);
    engine.apply(case, CaseAction::Start(id), at)
}

#[test]
fn process_task_auto_starts_at_case_start_and_completes_in_quiescence() {
    // The composed task has no entry criteria and a ManualActivationRule
    // evaluating FALSE, so the entry decision auto-starts it (§8.6.2) during
    // `CaseEngine::start`; the executor is invoked inside the same call and
    // the completed invocation completes the task, which settles the
    // auto-complete case.
    let executor = Arc::new(ScriptedExecutor::answering(completed_with(Vec::new())));
    let engine = CaseEngine::new(definition(
        vec![
            root(&["review"], true),
            composed_task(
                "review",
                TaskCompositionKind::Process,
                "http://example.com/bpmn/loan-review",
                Vec::new(),
                Some(Rule {
                    condition: Some(expr("false")),
                }),
            ),
        ],
        vec![],
        true,
    ))
    .unwrap()
    .with_task_executor(TaskCompositionKind::Process, executor.clone());

    let (case, events) = engine.start(CaseId::new("c1"), t(0)).unwrap();
    assert_eq!(state_of(&case, "review"), PlanItemState::Completed);
    assert_eq!(case.state(), CaseState::Completed);
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemStarted { definition, .. } if *definition == pid("review"))));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemCompleted { definition, .. } if *definition == pid("review"))));

    let calls = executor.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].kind, TaskCompositionKind::Process);
    assert_eq!(
        calls[0].reference.as_deref(),
        Some("http://example.com/bpmn/loan-review")
    );
    assert!(calls[0].is_blocking);
    assert!(calls[0].inputs.is_empty());
}

#[test]
fn output_mapping_writes_update_when_the_item_already_exists() {
    // The mapped output lands in an already-created item: the engine emits
    // an `update` (create-before-update rule), and the value replaces the
    // content.
    let executor = Arc::new(ScriptedExecutor::answering(completed_with(vec![
        ParameterValue::new("result", json!({"status": "ok"})),
    ])));
    let engine = CaseEngine::new(definition(
        vec![
            root(&["call"], false),
            composed_task(
                "call",
                TaskCompositionKind::Process,
                "p1",
                vec![
                    mapping(MappingDirection::Input, "in", "in_cfi"),
                    mapping(MappingDirection::Output, "result", "out_cfi"),
                ],
                None,
            ),
        ],
        vec![cfi_item("in_cfi"), cfi_item("out_cfi")],
        false,
    ))
    .unwrap()
    .with_task_executor(TaskCompositionKind::Process, executor.clone());

    let (mut case, _) = engine.start(CaseId::new("c2"), t(0)).unwrap();
    engine
        .apply(
            &mut case,
            CaseAction::CaseFileCreate(CaseFileItemId::new("in_cfi"), Some(json!({"v": 1}))),
            t(1),
        )
        .unwrap();
    engine
        .apply(
            &mut case,
            CaseAction::CaseFileCreate(CaseFileItemId::new("out_cfi"), Some(json!({"old": true}))),
            t(2),
        )
        .unwrap();
    let events = start_task(&engine, &mut case, "call", t(3)).unwrap();

    let calls = executor.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].inputs,
        vec![ParameterValue::new("in", json!({"v": 1}))]
    );
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::CaseFileTransition {
            definition, transition: CaseFileItemTransition::Update, ..
        } if *definition == CaseFileItemId::new("out_cfi"))));
    assert_eq!(value_of(&case, "out_cfi"), Some(json!({"status": "ok"})));
    assert_eq!(state_of(&case, "call"), PlanItemState::Completed);
}

#[test]
fn input_mapping_to_an_uncreated_item_fails_the_apply() {
    // The task's input mapping reads a case file item that was never
    // created: the engine fails loudly (the executor is never invoked) with
    // a mapping error instead of silently passing garbage.
    let executor = Arc::new(ScriptedExecutor::answering(completed_with(Vec::new())));
    let engine = CaseEngine::new(definition(
        vec![
            root(&["call"], false),
            composed_task(
                "call",
                TaskCompositionKind::Process,
                "p1",
                vec![mapping(MappingDirection::Input, "in", "in_cfi")],
                None,
            ),
        ],
        vec![cfi_item("in_cfi")],
        false,
    ))
    .unwrap()
    .with_task_executor(TaskCompositionKind::Process, executor.clone());

    let (mut case, _) = engine.start(CaseId::new("c3"), t(0)).unwrap();
    let error = start_task(&engine, &mut case, "call", t(1)).unwrap_err();
    assert!(matches!(
        error,
        EngineError::TaskMapping(TaskMappingError::InputUnavailable { parameter, .. })
            if parameter == "in"
    ));
    assert!(executor.calls().is_empty());
    assert_eq!(state_of(&case, "call"), PlanItemState::Active);
}

#[test]
fn output_transformation_is_applied_before_writing() {
    // The transformation expression runs on the executor's output value
    // (exposed under the parameter name and `value`) before the case file
    // write.
    let executor = Arc::new(ScriptedExecutor::answering(completed_with(vec![
        ParameterValue::new("score", json!(5)),
    ])));
    let mut out_mapping = mapping(MappingDirection::Output, "score", "result_cfi");
    out_mapping.transformation = Some(expr("value * 2"));
    let engine = CaseEngine::new(definition(
        vec![
            root(&["call"], false),
            composed_task(
                "call",
                TaskCompositionKind::Decision,
                "d1",
                vec![out_mapping],
                None,
            ),
        ],
        vec![cfi_item("result_cfi")],
        false,
    ))
    .unwrap()
    .with_task_executor(TaskCompositionKind::Decision, executor.clone());

    let (mut case, _) = engine.start(CaseId::new("c4"), t(0)).unwrap();
    start_task(&engine, &mut case, "call", t(1)).unwrap();
    assert_eq!(value_of(&case, "result_cfi"), Some(json!(10)));
    assert_eq!(state_of(&case, "call"), PlanItemState::Completed);
}

#[test]
fn case_task_invokes_the_case_executor_and_reports_the_reference() {
    // A CaseTask goes through the same seam; here the executor stands in for
    // the deferred child-case factory (it would run the referenced case to
    // completion and return its outputs). No executor registered for `Case`
    // → the documented error.
    let executor = Arc::new(ScriptedExecutor::answering(completed_with(Vec::new())));
    let engine = CaseEngine::new(definition(
        vec![
            root(&["launch"], false),
            composed_task(
                "launch",
                TaskCompositionKind::Case,
                "child_case_1",
                Vec::new(),
                None,
            ),
        ],
        vec![],
        false,
    ))
    .unwrap()
    .with_task_executor(TaskCompositionKind::Case, executor.clone());

    let (mut case, _) = engine.start(CaseId::new("c5"), t(0)).unwrap();
    start_task(&engine, &mut case, "launch", t(1)).unwrap();
    let calls = executor.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].kind, TaskCompositionKind::Case);
    assert_eq!(calls[0].reference.as_deref(), Some("child_case_1"));
    assert_eq!(state_of(&case, "launch"), PlanItemState::Completed);

    // Without a registered Case executor the activation errors loudly.
    let engine = CaseEngine::new(definition(
        vec![
            root(&["launch"], false),
            composed_task(
                "launch",
                TaskCompositionKind::Case,
                "child_case_1",
                Vec::new(),
                None,
            ),
        ],
        vec![],
        false,
    ))
    .unwrap();
    let (mut case, _) = engine.start(CaseId::new("c6"), t(0)).unwrap();
    let error = start_task(&engine, &mut case, "launch", t(1)).unwrap_err();
    assert!(matches!(
        error,
        EngineError::UnsupportedTask {
            kind: TaskCompositionKind::Case,
            ..
        }
    ));
}

#[test]
fn executor_registration_replaces_previous_registrations() {
    let first = Arc::new(ScriptedExecutor::answering(completed_with(Vec::new())));
    let second = Arc::new(ScriptedExecutor::answering(completed_with(Vec::new())));
    let engine = CaseEngine::new(definition(
        vec![
            root(&["call"], false),
            composed_task("call", TaskCompositionKind::Process, "p1", Vec::new(), None),
        ],
        vec![],
        false,
    ))
    .unwrap()
    .with_task_executor(TaskCompositionKind::Process, first.clone())
    .with_task_executor(TaskCompositionKind::Process, second.clone());

    let (mut case, _) = engine.start(CaseId::new("c7"), t(0)).unwrap();
    start_task(&engine, &mut case, "call", t(1)).unwrap();
    assert!(first.calls().is_empty());
    assert_eq!(second.calls().len(), 1);
}

#[test]
fn engine_construction_rejects_unparseable_mapping_transformations() {
    // A transformation whose source cannot parse fails engine construction
    // like bad sentry if-parts do. The AST-less expression mirrors what
    // plain serde deserialization yields (rehydration re-parses and would
    // also reject it; engine construction checks independently of it).
    let bare: Expression =
        serde_json::from_str(r#"{"language":"Feel","source":"value.amount >"}"#).unwrap();
    assert!(bare.ast().is_none());
    let mut bad_mapping = mapping(MappingDirection::Output, "score", "result_cfi");
    bad_mapping.transformation = Some(bare);
    let engine = CaseEngine::new(definition(
        vec![
            root(&["call"], false),
            composed_task(
                "call",
                TaskCompositionKind::Decision,
                "d1",
                vec![bad_mapping],
                None,
            ),
        ],
        vec![cfi_item("result_cfi")],
        false,
    ));
    assert!(matches!(engine, Err(EngineError::Expression(_))));
}

#[test]
fn milestone_watches_a_worker_started_process_task_complete() {
    // Sentry wiring over a ProcessTask completion driven through a stage
    // with a RequiredRule milestone: proves composed-task completion behaves
    // like any other task completion for downstream criteria.
    let executor = Arc::new(ScriptedExecutor::answering(completed_with(Vec::new())));
    let review = composed_task(
        "review",
        TaskCompositionKind::Process,
        "p1",
        Vec::new(),
        None,
    );
    let milestone = PlanItemDefinition {
        id: pid("reviewed"),
        name: "Reviewed".to_owned(),
        kind: PlanItemKind::Milestone(cmmn_core::definition::MilestoneDefinition {}),
        entry_criteria: vec![Criterion {
            id: CriterionId::new("crit_reviewed"),
            sentry_ref: SentryId::new("sentry_reviewed"),
        }],
        exit_criteria: Vec::new(),
        control: None,
    };
    let mut def = definition(
        vec![root(&["review", "reviewed"], false), review, milestone],
        vec![],
        false,
    );
    def.plan_model.sentries.insert(
        SentryId::new("sentry_reviewed"),
        Sentry {
            id: SentryId::new("sentry_reviewed"),
            on_parts: vec![cmmn_core::definition::OnPart::PlanItem {
                source: pid("review"),
                event: PlanItemTransition::Complete,
            }],
            if_part: None,
        },
    );
    let engine = CaseEngine::new(def)
        .unwrap()
        .with_task_executor(TaskCompositionKind::Process, executor.clone());
    let (mut case, _) = engine.start(CaseId::new("c8"), t(0)).unwrap();
    let events = start_task(&engine, &mut case, "review", t(1)).unwrap();
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::SentrySatisfied { sentry, .. } if *sentry == SentryId::new("sentry_reviewed"))));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemOccurred { definition, .. } if *definition == pid("reviewed"))));
    assert_eq!(state_of(&case, "reviewed"), PlanItemState::Completed);
}
