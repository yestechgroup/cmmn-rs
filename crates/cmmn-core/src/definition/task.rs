//! Task definitions.

use crate::expression::Expression;
use crate::ids::{CaseFileItemId, RoleId};

/// The type of a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TaskType {
    /// A human task.
    User,
    /// A task invoking a process.
    Process,
    /// A task invoking a decision (DMN).
    Decision,
    /// A task starting a child case.
    CaseTask,
    /// A task with no behavior.
    Empty,
}

/// The kind of external behavior a composition task invokes (M2d).
///
/// This is the tag of a [`TaskComposition`] and the key the engine's task
/// executor registry is indexed by ([`TaskType`] keeps its historical role
/// as the definition tag; the two must agree — validation enforces it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum TaskCompositionKind {
    /// A business process (§5.4.10.5 `ProcessTask`).
    Process,
    /// Another case (§5.4.10.6 `CaseTask`).
    Case,
    /// A decision (§5.4.10.7 `DecisionTask`).
    Decision,
}

/// The composition payload of a Process/Case/Decision task (M2d).
///
/// Modeled close to the XSD (`tProcessTask`/`tCaseTask`/`tDecisionTask`
/// extend `tTask` with a reference and `parameterMapping` children), with
/// one documented simplification: the spec's `Parameter` indirection — task
/// input/output `CaseParameter`s bound to case file items via `bindingRef`,
/// mapped to the invoked element's own parameters — is replaced by direct
/// [`ParameterMapping`]s between a case file item of this case and a named
/// parameter of the invoked process/case/decision (§5.4.10.2/5.4.10.3
/// simplified; the XSD `bindingRef`-bound `CaseParameter` objects are not
/// materialized).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum TaskComposition {
    /// Invokes a business process (§5.4.10.5).
    Process(ProcessTaskDefinition),
    /// Invokes another case with its own case file (§5.4.10.6).
    Case(CaseTaskDefinition),
    /// Invokes a decision (§5.4.10.7).
    Decision(DecisionTaskDefinition),
}

/// The XSD default of `tTask.isBlocking` (Table 5.39): TRUE.
fn blocking_default() -> bool {
    true
}

impl TaskComposition {
    /// The kind of the invoked behavior.
    pub fn kind(&self) -> TaskCompositionKind {
        match self {
            TaskComposition::Process(_) => TaskCompositionKind::Process,
            TaskComposition::Case(_) => TaskCompositionKind::Case,
            TaskComposition::Decision(_) => TaskCompositionKind::Decision,
        }
    }

    /// Whether the task waits for the invoked behavior to complete
    /// (Table 5.39 `isBlocking`; default TRUE). A non-blocking task
    /// completes immediately upon activation and MUST NOT carry output
    /// mappings (Table 5.39 — validation).
    pub fn is_blocking(&self) -> bool {
        match self {
            TaskComposition::Process(task) => task.is_blocking,
            TaskComposition::Case(task) => task.is_blocking,
            TaskComposition::Decision(task) => task.is_blocking,
        }
    }

    /// The referenced process/case/decision (`processRef`/`caseRef`/
    /// `decisionRef`): a registry key for the executor. The spec's
    /// design-time QName or a run-time `*RefExpression` — the QName of an
    /// existing process/case/decision known to the executing environment.
    pub fn reference(&self) -> Option<&str> {
        match self {
            TaskComposition::Process(task) => task.process_ref.as_deref(),
            TaskComposition::Case(task) => task.case_ref.as_deref(),
            TaskComposition::Decision(task) => task.decision_ref.as_deref(),
        }
    }

    /// The parameter mappings between this case and the invoked element.
    pub fn mappings(&self) -> &[ParameterMapping] {
        match self {
            TaskComposition::Process(task) => &task.mappings,
            TaskComposition::Case(task) => &task.mappings,
            TaskComposition::Decision(task) => &task.mappings,
        }
    }

    /// Mutable access to the parameter mappings (rehydration).
    pub fn mappings_mut(&mut self) -> &mut Vec<ParameterMapping> {
        match self {
            TaskComposition::Process(task) => &mut task.mappings,
            TaskComposition::Case(task) => &mut task.mappings,
            TaskComposition::Decision(task) => &mut task.mappings,
        }
    }
}

/// The XSD shape of a `tProcessTask` (Table 5.44): the process reference and
/// its parameter mappings.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ProcessTaskDefinition {
    /// A reference to the process to invoke (§5.4.10.5 `processRef`).
    pub process_ref: Option<String>,
    /// Whether the task waits for the process to complete before completing
    /// (Table 5.39 `isBlocking`, default TRUE).
    #[serde(default = "blocking_default")]
    pub is_blocking: bool,
    /// How the task's parameters map to the process parameters.
    pub mappings: Vec<ParameterMapping>,
}

/// The XSD shape of a `tCaseTask` (Table 5.47): the case reference and its
/// parameter mappings.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CaseTaskDefinition {
    /// A reference to the case to invoke (§5.4.10.6 `caseRef`): a registry
    /// key the executor resolves to a [`crate::definition::CaseDefinition`].
    pub case_ref: Option<String>,
    /// Whether the task waits for the invoked case to complete (Table 5.39
    /// `isBlocking`, default TRUE).
    #[serde(default = "blocking_default")]
    pub is_blocking: bool,
    /// How the task's parameters map to the invoked case's parameters.
    pub mappings: Vec<ParameterMapping>,
}

/// The XSD shape of a `tDecisionTask` (Table 5.48): the decision reference
/// and its parameter mappings.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DecisionTaskDefinition {
    /// A reference to the decision to invoke (§5.4.10.7 `decisionRef`): a
    /// registry key the executor resolves to a DMN decision (this engine
    /// does not evaluate DMN itself).
    pub decision_ref: Option<String>,
    /// Whether the task waits for the decision to complete (Table 5.39
    /// `isBlocking`, default TRUE).
    #[serde(default = "blocking_default")]
    pub is_blocking: bool,
    /// How the task's parameters map to the decision's parameters.
    pub mappings: Vec<ParameterMapping>,
}

/// The direction of a [`ParameterMapping`]: whether the value crosses the
/// case boundary on the way in (read from the case file, handed to the
/// invoked process/case/decision) or on the way out (received from it and
/// written to the case file).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum MappingDirection {
    /// Read from the case file before invocation.
    Input,
    /// Written to the case file after the invocation completed.
    Output,
}

/// A mapping between a case file item of this case and a named parameter of
/// the invoked process/case/decision (CMMN 1.1 §5.4.10.2 `ParameterMapping`,
/// simplified — see [`TaskComposition`]).
///
/// The spec connects two `Parameter`s (`sourceRef`/`targetRef`) with an
/// optional `transformation` expression. In this IR the case-side parameter
/// is always the bound case file item, the invoked-side parameter is a
/// plain name, and the direction is explicit (the XSD infers it from which
/// parameter list the mapping's parameters live in). A non-blocking task
/// MUST NOT carry output mappings (Table 5.39: no outputs).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ParameterMapping {
    /// The direction of the transfer.
    pub direction: MappingDirection,
    /// The name of the parameter on the invoked side: the key under which
    /// the value appears in the task executor's request inputs and result
    /// outputs (cmmn-engine `TaskRequest`/`TaskResult`).
    pub parameter: String,
    /// The case file item bound on this case's side.
    pub case_file_item: CaseFileItemId,
    /// An optional FEEL transformation applied to the transferred value:
    /// after reading (input) or before writing (output). The expression
    /// evaluates against a scope exposing the value under its own
    /// `parameter` name and under `value`.
    pub transformation: Option<Expression>,
}

/// How a task instance is planned (created) at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PlanningMode {
    /// No planning behavior defined.
    None,
    /// Planned manually by a case user.
    Manual,
    /// Planned automatically when entry criteria are satisfied.
    Automatic,
}

/// Definition of a task plan item.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TaskDefinition {
    /// The task type.
    pub task_type: TaskType,
    /// The role required to perform the task, if any.
    pub required_role: Option<RoleId>,
    /// How the task is planned.
    pub planning_mode: PlanningMode,
    /// The composition payload of a Process/Case/Decision task (M2d);
    /// absent for User and Empty tasks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub composition: Option<TaskComposition>,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::expression::ExpressionLanguage;

    fn user_task() -> TaskDefinition {
        TaskDefinition {
            task_type: TaskType::User,
            required_role: Some(RoleId::new("claimant")),
            planning_mode: PlanningMode::Manual,
            composition: None,
        }
    }

    #[test]
    fn roundtrips_through_json() {
        let task = user_task();
        let json = serde_json::to_string(&task).unwrap();
        let back: TaskDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(back, task);
    }

    #[test]
    fn task_type_serializes_as_string() {
        let json = serde_json::to_string(&TaskType::CaseTask).unwrap();
        assert_eq!(json, "\"CaseTask\"");
    }

    #[test]
    fn plain_task_omits_composition_field() {
        // The composition field is skipped when absent, keeping the M1 JSON
        // shape of User/Empty tasks byte-stable (fixture compatibility).
        let json = serde_json::to_string(&user_task()).unwrap();
        assert_eq!(
            json,
            r#"{"task_type":"User","required_role":"claimant","planning_mode":"Manual"}"#
        );
        // ...and deserializing without the field yields `None`.
        let back: TaskDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(back.composition, None);
    }

    #[test]
    fn composition_roundtrips_externally_tagged() {
        let task = TaskDefinition {
            task_type: TaskType::Decision,
            required_role: None,
            planning_mode: PlanningMode::None,
            composition: Some(TaskComposition::Decision(DecisionTaskDefinition {
                decision_ref: Some("rating".to_owned()),
                is_blocking: true,
                mappings: vec![ParameterMapping {
                    direction: MappingDirection::Input,
                    parameter: "amount".to_owned(),
                    case_file_item: CaseFileItemId::new("application"),
                    transformation: Some(
                        Expression::parse(ExpressionLanguage::Feel, "value.amount").unwrap(),
                    ),
                }],
            })),
        };
        let json = serde_json::to_string(&task).unwrap();
        let back: TaskDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(back, task);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["composition"]["Decision"]["decision_ref"], "rating");
        assert_eq!(value["composition"]["Decision"]["is_blocking"], true);
        assert_eq!(
            value["composition"]["Decision"]["mappings"][0]["case_file_item"],
            "application"
        );
    }

    #[test]
    fn is_blocking_defaults_to_true_when_omitted() {
        // XSD: `tTask.isBlocking` defaults to TRUE (Table 5.39).
        let json = r#"{"process_ref":"loan_process","mappings":[]}"#;
        let task: ProcessTaskDefinition = serde_json::from_str(json).unwrap();
        assert!(task.is_blocking);
        let json = r#"{"process_ref":null,"is_blocking":false,"mappings":[]}"#;
        let task: ProcessTaskDefinition = serde_json::from_str(json).unwrap();
        assert!(!task.is_blocking);
    }

    #[test]
    fn composition_accessors_agree_with_the_variant() {
        let process = TaskComposition::Process(ProcessTaskDefinition {
            process_ref: Some("p".to_owned()),
            is_blocking: true,
            mappings: Vec::new(),
        });
        assert_eq!(process.kind(), TaskCompositionKind::Process);
        assert_eq!(process.reference(), Some("p"));
        assert!(process.is_blocking());
        let case_task = TaskComposition::Case(CaseTaskDefinition {
            case_ref: None,
            is_blocking: false,
            mappings: Vec::new(),
        });
        assert_eq!(case_task.kind(), TaskCompositionKind::Case);
        assert_eq!(case_task.reference(), None);
        assert!(!case_task.is_blocking());
        let decision = TaskComposition::Decision(DecisionTaskDefinition {
            decision_ref: Some("d".to_owned()),
            is_blocking: true,
            mappings: Vec::new(),
        });
        assert_eq!(decision.kind(), TaskCompositionKind::Decision);
        assert_eq!(decision.reference(), Some("d"));
    }

    #[test]
    fn kind_enum_serializes_as_string() {
        for (kind, json) in [
            (TaskCompositionKind::Process, "\"Process\""),
            (TaskCompositionKind::Case, "\"Case\""),
            (TaskCompositionKind::Decision, "\"Decision\""),
        ] {
            assert_eq!(serde_json::to_string(&kind).unwrap(), json);
        }
        assert_eq!(
            serde_json::to_string(&MappingDirection::Input).unwrap(),
            "\"Input\""
        );
        assert_eq!(
            serde_json::to_string(&MappingDirection::Output).unwrap(),
            "\"Output\""
        );
    }
}
