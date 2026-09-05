//! The static model of a CMMN case ("what can happen"), stored as a flat graph.

mod case;
mod case_file;
mod event_listener;
mod milestone;
mod plan;
mod plan_item;
mod planning;
mod role;
mod sentry;
mod stage;
mod task;

pub use crate::definition::case::CaseDefinition;
pub use crate::definition::case_file::{
    CaseFileItemDefinition, CaseFileModel, Multiplicity, PropertyDefinition,
};
pub use crate::definition::event_listener::EventListenerDefinition;
pub use crate::definition::milestone::MilestoneDefinition;
pub use crate::definition::plan::CasePlanModel;
pub use crate::definition::plan_item::{
    Criterion, PlanItemControl, PlanItemDefinition, PlanItemKind, Rule,
};
pub use crate::definition::planning::{
    ApplicabilityRule, DiscretionaryItem, PlanningTable, PlanningTableContext,
};
pub use crate::definition::role::Role;
pub use crate::definition::sentry::{CaseFileItemTransition, OnPart, PlanItemTransition, Sentry};
pub use crate::definition::stage::StageDefinition;
pub use crate::definition::task::{
    CaseTaskDefinition, DecisionTaskDefinition, MappingDirection, ParameterMapping, PlanningMode,
    ProcessTaskDefinition, TaskComposition, TaskCompositionKind, TaskDefinition, TaskType,
};

use thiserror::Error;

/// An error found while validating a [`CaseDefinition`].
#[derive(Debug, Clone, PartialEq, Error)]
pub enum DefinitionError {
    /// The case plan root does not exist among the plan item definitions.
    #[error("case plan root `{plan_item_id}` does not exist as a plan item")]
    CasePlanRootMissing {
        /// The missing root plan item identifier.
        plan_item_id: String,
    },
    /// The case plan root exists but is not a stage.
    #[error("case plan root `{plan_item_id}` must be a stage")]
    CasePlanRootNotStage {
        /// The root plan item identifier.
        plan_item_id: String,
    },
    /// A stage references a child plan item that does not exist.
    #[error("stage `{stage_id}` references unknown plan item `{child_id}`")]
    UnknownStageChild {
        /// The stage holding the dangling reference.
        stage_id: String,
        /// The missing child plan item identifier.
        child_id: String,
    },
    /// The stage hierarchy contains a cycle.
    #[error("stage hierarchy contains a cycle through: {}", item_ids.join(", "))]
    StageCycle {
        /// Plan item identifiers forming the cycle.
        item_ids: Vec<String>,
    },
    /// A criterion references a sentry that does not exist.
    #[error(
        "criterion `{criterion_id}` on plan item `{plan_item_id}` references unknown sentry `{sentry_id}`"
    )]
    UnknownCriterionSentry {
        /// The plan item holding the criterion.
        plan_item_id: String,
        /// The criterion with the dangling reference.
        criterion_id: String,
        /// The missing sentry identifier.
        sentry_id: String,
    },
    /// A sentry on-part references a plan item that does not exist.
    #[error("sentry `{sentry_id}` on-part references unknown plan item `{plan_item_id}`")]
    UnknownOnPartPlanItem {
        /// The sentry holding the dangling reference.
        sentry_id: String,
        /// The missing plan item identifier.
        plan_item_id: String,
    },
    /// A sentry on-part references a case file item that does not exist.
    #[error("sentry `{sentry_id}` on-part references unknown case file item `{case_file_item_id}`")]
    UnknownOnPartCaseFileItem {
        /// The sentry holding the dangling reference.
        sentry_id: String,
        /// The missing case file item identifier.
        case_file_item_id: String,
    },
    /// A case file item references a child that does not exist.
    #[error("case file item `{parent_id}` references unknown child `{child_id}`")]
    UnknownCaseFileChild {
        /// The case file item holding the dangling reference.
        parent_id: String,
        /// The missing child case file item identifier.
        child_id: String,
    },
    /// The case file hierarchy contains a cycle.
    #[error("case file hierarchy contains a cycle through: {}", item_ids.join(", "))]
    CaseFileCycle {
        /// Case file item identifiers forming the cycle.
        item_ids: Vec<String>,
    },
    /// A task requires a role that does not exist in the case roles.
    #[error("plan item `{plan_item_id}` requires unknown role `{role_id}`")]
    UnknownRole {
        /// The plan item requiring the role.
        plan_item_id: String,
        /// The missing role identifier.
        role_id: String,
    },
    /// A plan item carries a rule that the spec forbids for its kind
    /// (Table 5.51/5.55: no rules at all on event listeners, no
    /// manual-activation rule on milestones).
    #[error("plan item `{plan_item_id}` must not carry a {rule} (Table 5.51/5.55)")]
    ForbiddenRule {
        /// The plan item holding the forbidden rule.
        plan_item_id: String,
        /// The forbidden rule name (`manual_activation_rule`, `required_rule`,
        /// or `repetition_rule`).
        rule: &'static str,
    },
    /// A plan item carries entry/exit criteria that the spec forbids for its
    /// definition kind (Table 5.24: a plan item defined by an EventListener
    /// must not have entry or exit criteria; one defined by a Milestone must
    /// not have exit criteria).
    #[error(
        "plan item `{plan_item_id}` is defined by a {plan_item_kind} and must not have {criterion_kind} criteria (Table 5.24)"
    )]
    ForbiddenCriteria {
        /// The plan item holding the forbidden criteria.
        plan_item_id: String,
        /// Whether the forbidden criteria are `entry` or `exit` criteria.
        criterion_kind: &'static str,
        /// The definition kind: `event listener` or `milestone`.
        plan_item_kind: &'static str,
    },
    /// A timer event listener carries no ISO-8601 duration. (Spec Table 5.19
    /// leaves `timerExpression` optional; the M2c model requires a literal
    /// duration — see DESIGN.md "Timer event listeners".)
    #[error(
        "timer event listener `{plan_item_id}` must carry an ISO-8601 duration (`duration_iso`)"
    )]
    TimerDurationMissing {
        /// The timer event listener plan item without a duration.
        plan_item_id: String,
    },
    /// A plan item has a repetition rule but its entry criteria all reference
    /// sentries without on-parts (Table 5.51: a repeated plan item MUST have
    /// either an entry criterion referring to a sentry with at least one
    /// on-part, or no entry criteria at all).
    #[error(
        "plan item `{plan_item_id}` has a repetition rule but no entry criterion with an on-part sentry"
    )]
    RepetitionRuleNeedsOnPartEntry {
        /// The plan item violating the repetition-rule constraint.
        plan_item_id: String,
    },
    /// A planning table references a stage/human task that does not exist as
    /// a plan item definition.
    #[error("planning table `{table_id}` references unknown context plan item `{context_id}`")]
    UnknownPlanningTableContext {
        /// The planning table holding the dangling reference.
        table_id: String,
        /// The missing context plan item definition.
        context_id: String,
    },
    /// A planning table's context plan item is not the required kind
    /// (a Stage for [`PlanningTableContext::Stage`] contexts, a User task for
    /// [`PlanningTableContext::HumanTask`] contexts).
    #[error("planning table `{table_id}` context `{context_id}` must be a {expected}, but is not")]
    InvalidPlanningTableContext {
        /// The planning table holding the invalid context.
        table_id: String,
        /// The offending context plan item definition.
        context_id: String,
        /// The kind the context should have been (`stage` or `user task`).
        expected: &'static str,
    },
    /// Two planning tables claim the same stage/human task as their context;
    /// a context definition owns at most one planning table.
    #[error("planning tables `{first_id}` and `{second_id}` share context `{context_id}`")]
    DuplicatePlanningTableContext {
        /// The first planning table.
        first_id: String,
        /// The second planning table.
        second_id: String,
        /// The shared context plan item definition.
        context_id: String,
    },
    /// A planning table references a discretionary item that does not exist.
    #[error("planning table `{table_id}` references unknown table item `{item_id}`")]
    UnknownPlanningTableItem {
        /// The planning table holding the dangling reference.
        table_id: String,
        /// The missing table item identifier.
        item_id: String,
    },
    /// A discretionary item references a plan item definition that does not
    /// exist.
    #[error("discretionary item `{item_id}` references unknown plan item `{definition_id}`")]
    UnknownDiscretionaryDefinition {
        /// The discretionary item holding the dangling reference.
        item_id: String,
        /// The missing plan item definition.
        definition_id: String,
    },
    /// A discretionary item references a plan item definition that is not a
    /// Task (discretionary stages are deferred — see DESIGN.md).
    #[error(
        "discretionary item `{item_id}` must reference a Task definition, got `{definition_id}`"
    )]
    DiscretionaryDefinitionNotTask {
        /// The discretionary item with the invalid reference.
        item_id: String,
        /// The referenced plan item definition.
        definition_id: String,
    },
    /// A planning table, nested table, or discretionary item references an
    /// applicability rule that does not exist.
    #[error("`{owner_id}` references unknown applicability rule `{rule_id}`")]
    UnknownApplicabilityRule {
        /// The table/item holding the dangling reference.
        owner_id: String,
        /// The missing applicability rule identifier.
        rule_id: String,
    },
    /// A planning table or discretionary item authorizes a role that does
    /// not exist in the case roles.
    #[error("`{owner_id}` authorizes unknown role `{role_id}`")]
    UnknownAuthorizedRole {
        /// The table/item holding the dangling reference.
        owner_id: String,
        /// The missing role identifier.
        role_id: String,
    },
    /// An external task (Process/Case/Decision, §5.4.10.5–7) carries no
    /// composition payload.
    #[error(
        "task `{plan_item_id}` has task_type `{task_type}` but carries no composition definition"
    )]
    MissingComposition {
        /// The task plan item without a composition payload.
        plan_item_id: String,
        /// The external task type.
        task_type: String,
    },
    /// A User/Empty task carries a composition payload.
    #[error(
        "task `{plan_item_id}` has task_type `{task_type}` but carries a composition definition"
    )]
    UnexpectedComposition {
        /// The task plan item with an unexpected composition payload.
        plan_item_id: String,
        /// The non-external task type.
        task_type: String,
    },
    /// The composition payload's kind disagrees with the task's `task_type`.
    #[error(
        "task `{plan_item_id}` has task_type `{task_type}` but its composition is a {composition_kind} task definition"
    )]
    CompositionKindMismatch {
        /// The task plan item with the mismatched composition.
        plan_item_id: String,
        /// The task's own type.
        task_type: String,
        /// The kind of the composition payload.
        composition_kind: String,
    },
    /// A parameter mapping references a case file item that does not exist
    /// in the case file model.
    #[error(
        "parameter mapping `{parameter}` of task `{plan_item_id}` references unknown case file item `{case_file_item_id}`"
    )]
    UnknownMappingCaseFileItem {
        /// The task holding the dangling mapping.
        plan_item_id: String,
        /// The mapping's parameter name.
        parameter: String,
        /// The missing case file item identifier.
        case_file_item_id: String,
    },
    /// A non-blocking task carries an output mapping (Table 5.39: a
    /// non-blocking task MUST NOT have outputs).
    #[error(
        "non-blocking task `{plan_item_id}` must not carry output mapping `{parameter}` (Table 5.39)"
    )]
    NonBlockingTaskHasOutputMapping {
        /// The non-blocking task holding the output mapping.
        plan_item_id: String,
        /// The output mapping's parameter name.
        parameter: String,
    },
}
