//! The case definition: root of the static model.

use indexmap::IndexMap;

use crate::definition::DefinitionError;
use crate::definition::case_file::CaseFileModel;
use crate::definition::event_listener::EventListenerDefinition;
use crate::definition::plan::CasePlanModel;
use crate::definition::plan_item::PlanItemKind;
use crate::definition::planning::{PlanningTable, PlanningTableContext};
use crate::definition::role::Role;
use crate::definition::sentry::OnPart;
use crate::definition::task::{MappingDirection, TaskCompositionKind, TaskDefinition, TaskType};
use crate::ids::{
    ApplicabilityRuleId, CaseDefinitionId, CaseFileItemId, PlanItemDefinitionId, PlanningTableId,
    RoleId,
};

/// The static definition of a case: what can happen.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CaseDefinition {
    /// Unique identifier of this case definition.
    pub id: CaseDefinitionId,
    /// Human-readable name.
    pub name: String,
    /// The case file model: hierarchical data items.
    pub case_file_model: CaseFileModel,
    /// The case plan model: all plan items and sentries, flat.
    pub plan_model: CasePlanModel,
    /// Case roles, keyed by role identifier.
    pub roles: IndexMap<RoleId, Role>,
}

impl CaseDefinition {
    /// Validates structural integrity of the whole definition.
    ///
    /// Checks the case plan root, stage child references, acyclicity of the
    /// stage and case file hierarchies, criterion/sentry references, sentry
    /// on-part references, task role references, rule applicability
    /// (Table 5.51/5.55), per-kind criteria restrictions and timer
    /// constraints (Table 5.24/§5.4.2.1), planning table / discretionary
    /// item structure (§5.4.9), and task composition payloads
    /// (§5.4.10.5–7).
    pub fn validate(&self) -> Result<(), DefinitionError> {
        self.validate_plan()?;
        self.validate_sentries()?;
        self.validate_case_file()?;
        self.validate_roles()?;
        self.validate_rules()?;
        self.validate_kind_constraints()?;
        self.validate_planning()?;
        self.validate_composition_tasks()?;
        Ok(())
    }

    /// Validates the case plan root and the stage hierarchy.
    fn validate_plan(&self) -> Result<(), DefinitionError> {
        let root_id = &self.plan_model.id;
        let root = self.plan_model.plan_items.get(root_id).ok_or_else(|| {
            DefinitionError::CasePlanRootMissing {
                plan_item_id: root_id.to_string(),
            }
        })?;
        if !matches!(root.kind, PlanItemKind::Stage(_)) {
            return Err(DefinitionError::CasePlanRootNotStage {
                plan_item_id: root_id.to_string(),
            });
        }
        let mut path: Vec<PlanItemDefinitionId> = Vec::new();
        self.visit_stage(root_id, &mut path)
    }

    /// Recursively visits a stage, detecting cycles through the current path.
    fn visit_stage(
        &self,
        stage_id: &PlanItemDefinitionId,
        path: &mut Vec<PlanItemDefinitionId>,
    ) -> Result<(), DefinitionError> {
        if path.contains(stage_id) {
            return Err(DefinitionError::StageCycle {
                item_ids: cycle_path(path, stage_id),
            });
        }
        path.push(stage_id.clone());
        let result = self.visit_stage_children(stage_id, path);
        path.pop();
        result
    }

    /// Visits the children of a stage, recursing only into nested stages.
    ///
    /// Only stages carry children, so non-stage kinds terminate recursion.
    fn visit_stage_children(
        &self,
        stage_id: &PlanItemDefinitionId,
        path: &mut Vec<PlanItemDefinitionId>,
    ) -> Result<(), DefinitionError> {
        let Some(item) = self.plan_model.plan_items.get(stage_id) else {
            return Ok(());
        };
        let PlanItemKind::Stage(stage) = &item.kind else {
            return Ok(());
        };
        for child_id in &stage.children {
            let Some(child) = self.plan_model.plan_items.get(child_id) else {
                return Err(DefinitionError::UnknownStageChild {
                    stage_id: stage_id.to_string(),
                    child_id: child_id.to_string(),
                });
            };
            if matches!(child.kind, PlanItemKind::Stage(_)) {
                self.visit_stage(child_id, path)?;
            }
        }
        Ok(())
    }

    /// Validates all criteria against existing sentries and all on-part
    /// references against existing plan items and case file items.
    fn validate_sentries(&self) -> Result<(), DefinitionError> {
        for (item_id, item) in &self.plan_model.plan_items {
            for criterion in item.entry_criteria.iter().chain(&item.exit_criteria) {
                if !self.plan_model.sentries.contains_key(&criterion.sentry_ref) {
                    return Err(DefinitionError::UnknownCriterionSentry {
                        plan_item_id: item_id.to_string(),
                        criterion_id: criterion.id.to_string(),
                        sentry_id: criterion.sentry_ref.to_string(),
                    });
                }
            }
        }
        for (sentry_id, sentry) in &self.plan_model.sentries {
            for on_part in &sentry.on_parts {
                match on_part {
                    OnPart::PlanItem { source, .. } => {
                        if !self.plan_model.plan_items.contains_key(source) {
                            return Err(DefinitionError::UnknownOnPartPlanItem {
                                sentry_id: sentry_id.to_string(),
                                plan_item_id: source.to_string(),
                            });
                        }
                    }
                    OnPart::CaseFileItem { source, .. } => {
                        if !self.case_file_model.items.contains_key(source) {
                            return Err(DefinitionError::UnknownOnPartCaseFileItem {
                                sentry_id: sentry_id.to_string(),
                                case_file_item_id: source.to_string(),
                            });
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Validates case file child references and acyclicity, starting at the roots.
    fn validate_case_file(&self) -> Result<(), DefinitionError> {
        let mut path: Vec<CaseFileItemId> = Vec::new();
        for root_id in &self.case_file_model.children {
            self.visit_case_file_item(root_id, &mut path)?;
        }
        Ok(())
    }

    /// Recursively visits a case file item, detecting cycles through the current path.
    fn visit_case_file_item(
        &self,
        item_id: &CaseFileItemId,
        path: &mut Vec<CaseFileItemId>,
    ) -> Result<(), DefinitionError> {
        if path.contains(item_id) {
            return Err(DefinitionError::CaseFileCycle {
                item_ids: cycle_path(path, item_id),
            });
        }
        let item = self.case_file_model.items.get(item_id).ok_or_else(|| {
            DefinitionError::UnknownCaseFileChild {
                parent_id: path
                    .last()
                    .map(|parent| parent.to_string())
                    .unwrap_or_else(|| "<root>".to_owned()),
                child_id: item_id.to_string(),
            }
        })?;
        path.push(item_id.clone());
        let mut result = Ok(());
        for child_id in &item.children {
            result = self.visit_case_file_item(child_id, path);
            if result.is_err() {
                break;
            }
        }
        path.pop();
        result
    }

    /// Validates that required roles of tasks exist in `roles`.
    fn validate_roles(&self) -> Result<(), DefinitionError> {
        for (item_id, item) in &self.plan_model.plan_items {
            if let PlanItemKind::Task(task) = &item.kind
                && let Some(role_id) = &task.required_role
                && !self.roles.contains_key(role_id)
            {
                return Err(DefinitionError::UnknownRole {
                    plan_item_id: item_id.to_string(),
                    role_id: role_id.to_string(),
                });
            }
        }
        Ok(())
    }

    /// Validates rule applicability per plan item kind (Table 5.51/5.55):
    /// event listeners carry no rules, milestones no manual-activation rule,
    /// and a repetition rule requires an entry criterion with an on-part
    /// sentry or no entry criteria at all.
    fn validate_rules(&self) -> Result<(), DefinitionError> {
        for (item_id, item) in &self.plan_model.plan_items {
            let Some(control) = &item.control else {
                continue;
            };
            if control.is_empty() {
                continue;
            }
            if matches!(item.kind, PlanItemKind::EventListener(_)) {
                for (rule, name) in [
                    (&control.manual_activation_rule, "manual_activation_rule"),
                    (&control.required_rule, "required_rule"),
                    (&control.repetition_rule, "repetition_rule"),
                ] {
                    if rule.is_some() {
                        return Err(DefinitionError::ForbiddenRule {
                            plan_item_id: item_id.to_string(),
                            rule: name,
                        });
                    }
                }
            }
            if control.manual_activation_rule.is_some()
                && matches!(item.kind, PlanItemKind::Milestone(_))
            {
                return Err(DefinitionError::ForbiddenRule {
                    plan_item_id: item_id.to_string(),
                    rule: "manual_activation_rule",
                });
            }
            if control.repetition_rule.is_some() && !item.entry_criteria.is_empty() {
                let has_on_part_entry = item.entry_criteria.iter().any(|criterion| {
                    self.plan_model
                        .sentries
                        .get(&criterion.sentry_ref)
                        .is_some_and(|sentry| !sentry.on_parts.is_empty())
                });
                if !has_on_part_entry {
                    return Err(DefinitionError::RepetitionRuleNeedsOnPartEntry {
                        plan_item_id: item_id.to_string(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Validates per-kind criteria and timer constraints (Table 5.24,
    /// §5.4.2.1): a plan item defined by an EventListener must not carry
    /// entry or exit criteria, a plan item defined by a Milestone must not
    /// carry exit criteria, and a Timer event listener must carry an
    /// ISO-8601 duration (M2c requirement; the spec's `timerExpression` is
    /// optional — the string itself is parsed at engine construction).
    fn validate_kind_constraints(&self) -> Result<(), DefinitionError> {
        for (item_id, item) in &self.plan_model.plan_items {
            match &item.kind {
                PlanItemKind::EventListener(EventListenerDefinition::Timer {
                    duration_iso: None,
                }) => {
                    return Err(DefinitionError::TimerDurationMissing {
                        plan_item_id: item_id.to_string(),
                    });
                }
                PlanItemKind::EventListener(_) => {}
                _ => continue,
            }
            let plan_item_kind = "event listener";
            for (has_criteria, criterion_kind) in [
                (!item.entry_criteria.is_empty(), "entry"),
                (!item.exit_criteria.is_empty(), "exit"),
            ] {
                if has_criteria {
                    return Err(DefinitionError::ForbiddenCriteria {
                        plan_item_id: item_id.to_string(),
                        criterion_kind,
                        plan_item_kind,
                    });
                }
            }
        }
        for (item_id, item) in &self.plan_model.plan_items {
            if matches!(item.kind, PlanItemKind::Milestone(_)) && !item.exit_criteria.is_empty() {
                return Err(DefinitionError::ForbiddenCriteria {
                    plan_item_id: item_id.to_string(),
                    criterion_kind: "exit",
                    plan_item_kind: "milestone",
                });
            }
        }
        Ok(())
    }

    /// Validates the composition payloads of Process/Case/Decision tasks
    /// (M2d; §5.4.10.5–7): only external tasks carry one and its kind agrees
    /// with the task's `task_type`, mapping case file item references
    /// resolve in the case file model, and non-blocking tasks carry no
    /// output mappings (Table 5.39: a non-blocking task MUST NOT have
    /// outputs).
    fn validate_composition_tasks(&self) -> Result<(), DefinitionError> {
        for (item_id, item) in &self.plan_model.plan_items {
            let PlanItemKind::Task(task) = &item.kind else {
                continue;
            };
            let expected = match task.task_type {
                TaskType::Process => Some(TaskCompositionKind::Process),
                TaskType::CaseTask => Some(TaskCompositionKind::Case),
                TaskType::Decision => Some(TaskCompositionKind::Decision),
                TaskType::User | TaskType::Empty => None,
            };
            let Some(expected) = expected else {
                if task.composition.is_some() {
                    return Err(DefinitionError::UnexpectedComposition {
                        plan_item_id: item_id.to_string(),
                        task_type: format!("{:?}", task.task_type),
                    });
                }
                continue;
            };
            let Some(composition) = &task.composition else {
                return Err(DefinitionError::MissingComposition {
                    plan_item_id: item_id.to_string(),
                    task_type: format!("{:?}", task.task_type),
                });
            };
            if composition.kind() != expected {
                return Err(DefinitionError::CompositionKindMismatch {
                    plan_item_id: item_id.to_string(),
                    task_type: format!("{:?}", task.task_type),
                    composition_kind: format!("{:?}", composition.kind()),
                });
            }
            for mapping in composition.mappings() {
                if !self
                    .case_file_model
                    .items
                    .contains_key(&mapping.case_file_item)
                {
                    return Err(DefinitionError::UnknownMappingCaseFileItem {
                        plan_item_id: item_id.to_string(),
                        parameter: mapping.parameter.clone(),
                        case_file_item_id: mapping.case_file_item.to_string(),
                    });
                }
                if !composition.is_blocking() && mapping.direction == MappingDirection::Output {
                    return Err(DefinitionError::NonBlockingTaskHasOutputMapping {
                        plan_item_id: item_id.to_string(),
                        parameter: mapping.parameter.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Validates the planning model (§5.4.9): planning table contexts
    /// reference existing stage/user-task definitions of the right kind,
    /// table items resolve to existing discretionary items, discretionary
    /// items reference existing Task definitions, and role /
    /// applicability-rule references resolve.
    fn validate_planning(&self) -> Result<(), DefinitionError> {
        let mut contexts: IndexMap<&str, &PlanningTableId> = IndexMap::new();
        for table in self.plan_model.planning_tables.values() {
            let context_id = match &table.context {
                PlanningTableContext::Stage(id) | PlanningTableContext::HumanTask(id) => id,
            };
            if let Some(previous) = contexts.get(context_id.0.as_str()) {
                return Err(DefinitionError::DuplicatePlanningTableContext {
                    first_id: previous.to_string(),
                    second_id: table.id.to_string(),
                    context_id: context_id.to_string(),
                });
            }
            contexts.insert(&context_id.0, &table.id);
            self.validate_planning_table_context(table)?;
            for item_id in &table.items {
                if !self.plan_model.discretionary_items.contains_key(item_id) {
                    return Err(DefinitionError::UnknownPlanningTableItem {
                        table_id: table.id.to_string(),
                        item_id: item_id.to_string(),
                    });
                }
            }
            for rule_id in &table.applicability_rules {
                self.validate_applicability_ref(table.id.to_string(), rule_id)?;
            }
            for role_id in &table.authorized_roles {
                self.validate_authorized_role(table.id.to_string(), role_id)?;
            }
        }
        self.validate_discretionary_items()?;
        Ok(())
    }
    /// Validates that a planning table's context references an existing plan
    /// item definition of the required kind.
    fn validate_planning_table_context(
        &self,
        table: &PlanningTable,
    ) -> Result<(), DefinitionError> {
        let (context_id, expected) = match &table.context {
            PlanningTableContext::Stage(id) => (id, "stage"),
            PlanningTableContext::HumanTask(id) => (id, "user task"),
        };
        let Some(context) = self.plan_model.plan_items.get(context_id) else {
            return Err(DefinitionError::UnknownPlanningTableContext {
                table_id: table.id.to_string(),
                context_id: context_id.to_string(),
            });
        };
        let is_valid = match &table.context {
            PlanningTableContext::Stage(_) => matches!(context.kind, PlanItemKind::Stage(_)),
            PlanningTableContext::HumanTask(_) => matches!(
                context.kind,
                PlanItemKind::Task(TaskDefinition {
                    task_type: TaskType::User,
                    ..
                })
            ),
        };
        if !is_valid {
            return Err(DefinitionError::InvalidPlanningTableContext {
                table_id: table.id.to_string(),
                context_id: context_id.to_string(),
                expected,
            });
        }
        Ok(())
    }

    /// Validates the applicability-rule reference of a planning table or
    /// discretionary item.
    fn validate_applicability_ref(
        &self,
        owner_id: String,
        rule_id: &ApplicabilityRuleId,
    ) -> Result<(), DefinitionError> {
        if self.plan_model.applicability_rules.contains_key(rule_id) {
            Ok(())
        } else {
            Err(DefinitionError::UnknownApplicabilityRule {
                owner_id,
                rule_id: rule_id.to_string(),
            })
        }
    }

    /// Validates the authorized-role reference of a planning table or
    /// discretionary item.
    fn validate_authorized_role(
        &self,
        owner_id: String,
        role_id: &RoleId,
    ) -> Result<(), DefinitionError> {
        if self.roles.contains_key(role_id) {
            Ok(())
        } else {
            Err(DefinitionError::UnknownAuthorizedRole {
                owner_id,
                role_id: role_id.to_string(),
            })
        }
    }

    /// Validates discretionary items: definition references resolve to Task
    /// definitions and role / applicability-rule references resolve.
    fn validate_discretionary_items(&self) -> Result<(), DefinitionError> {
        for item in self.plan_model.discretionary_items.values() {
            let Some(definition) = self.plan_model.plan_items.get(&item.definition_ref) else {
                return Err(DefinitionError::UnknownDiscretionaryDefinition {
                    item_id: item.id.to_string(),
                    definition_id: item.definition_ref.to_string(),
                });
            };
            if !matches!(definition.kind, PlanItemKind::Task(_)) {
                return Err(DefinitionError::DiscretionaryDefinitionNotTask {
                    item_id: item.id.to_string(),
                    definition_id: item.definition_ref.to_string(),
                });
            }
            for rule_id in &item.applicability_rules {
                self.validate_applicability_ref(item.id.to_string(), rule_id)?;
            }
            for role_id in &item.authorized_roles {
                self.validate_authorized_role(item.id.to_string(), role_id)?;
            }
        }
        Ok(())
    }
}

/// Formats the cycle segment of `path` starting at `start` (inclusive),
/// closing the loop by repeating `start`.
fn cycle_path<T: std::fmt::Display + PartialEq>(path: &[T], start: &T) -> Vec<String> {
    let offset = path.iter().position(|id| id == start).unwrap_or(0);
    let mut cycle: Vec<String> = path[offset..].iter().map(|id| id.to_string()).collect();
    cycle.push(start.to_string());
    cycle
}

#[cfg(test)]
pub(crate) mod test_support {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use crate::definition::CaseDefinition;
    use crate::definition::case_file::{CaseFileItemDefinition, CaseFileModel, Multiplicity};
    use crate::definition::milestone::MilestoneDefinition;
    use crate::definition::plan::CasePlanModel;
    use crate::definition::plan_item::{Criterion, PlanItemDefinition, PlanItemKind};
    use crate::definition::role::Role;
    use crate::definition::sentry::{OnPart, PlanItemTransition, Sentry};
    use crate::definition::stage::StageDefinition;
    use crate::definition::task::{PlanningMode, TaskDefinition, TaskType};
    use crate::expression::{Expression, ExpressionLanguage};
    use crate::ids::{
        CaseDefinitionId, CaseFileItemId, CriterionId, PlanItemDefinitionId, RoleId, SentryId,
    };
    use indexmap::IndexMap;

    /// Builds a plain task plan item definition.
    pub(crate) fn task_item(id: &str) -> PlanItemDefinition {
        PlanItemDefinition {
            id: PlanItemDefinitionId::new(id),
            name: id.to_owned(),
            kind: PlanItemKind::Task(TaskDefinition {
                task_type: TaskType::User,
                required_role: None,
                planning_mode: PlanningMode::None,
                composition: None,
            }),
            entry_criteria: Vec::new(),
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    /// Builds a stage plan item definition with the given children.
    pub(crate) fn stage_item(id: &str, children: &[&str]) -> PlanItemDefinition {
        PlanItemDefinition {
            id: PlanItemDefinitionId::new(id),
            name: id.to_owned(),
            kind: PlanItemKind::Stage(StageDefinition {
                children: children
                    .iter()
                    .map(|child| PlanItemDefinitionId::new(*child))
                    .collect(),
                auto_complete: false,
            }),
            entry_criteria: Vec::new(),
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    /// Builds a milestone plan item definition with the given entry criterion.
    pub(crate) fn milestone_item(
        id: &str,
        criterion_id: &str,
        sentry_id: &str,
    ) -> PlanItemDefinition {
        PlanItemDefinition {
            id: PlanItemDefinitionId::new(id),
            name: id.to_owned(),
            kind: PlanItemKind::Milestone(MilestoneDefinition {}),
            entry_criteria: vec![criterion(criterion_id, sentry_id)],
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    /// Builds a criterion referencing the given sentry.
    pub(crate) fn criterion(id: &str, sentry: &str) -> Criterion {
        Criterion {
            id: CriterionId::new(id),
            sentry_ref: SentryId::new(sentry),
        }
    }

    /// Builds a minimal valid case definition used as test fixture base.
    pub(crate) fn good_case() -> CaseDefinition {
        let case_file_item = CaseFileItemDefinition {
            id: CaseFileItemId::new("cfi_1"),
            name: "Document".to_owned(),
            multiplicity: Multiplicity::ZeroOrOne,
            children: Vec::new(),
            properties: Vec::new(),
        };
        let case_file_model = CaseFileModel {
            items: IndexMap::from([(CaseFileItemId::new("cfi_1"), case_file_item)]),
            children: vec![CaseFileItemId::new("cfi_1")],
        };

        let mut plan_items = IndexMap::new();
        plan_items.insert(
            PlanItemDefinitionId::new("root"),
            stage_item("root", &["task_1", "milestone_1"]),
        );
        plan_items.insert(PlanItemDefinitionId::new("task_1"), task_item("task_1"));
        plan_items.insert(
            PlanItemDefinitionId::new("milestone_1"),
            milestone_item("milestone_1", "crit_1", "sentry_1"),
        );

        let sentry = Sentry {
            id: SentryId::new("sentry_1"),
            on_parts: vec![OnPart::PlanItem {
                source: PlanItemDefinitionId::new("task_1"),
                event: PlanItemTransition::Complete,
            }],
            if_part: Some(Expression::parse(ExpressionLanguage::Feel, "true").unwrap()),
        };

        let plan_model = CasePlanModel {
            id: PlanItemDefinitionId::new("root"),
            name: "Case plan".to_owned(),
            plan_items,
            sentries: IndexMap::from([(SentryId::new("sentry_1"), sentry)]),
            planning_tables: IndexMap::new(),
            discretionary_items: IndexMap::new(),
            applicability_rules: IndexMap::new(),
            auto_complete: false,
        };

        let roles = IndexMap::from([(
            RoleId::new("claimant"),
            Role {
                id: RoleId::new("claimant"),
                name: "Claimant".to_owned(),
            },
        )]);

        CaseDefinition {
            id: CaseDefinitionId::new("case_1"),
            name: "Test case".to_owned(),
            case_file_model,
            plan_model,
            roles,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::definition::sentry::{CaseFileItemTransition, PlanItemTransition, Sentry};
    use crate::definition::task::{
        CaseTaskDefinition, DecisionTaskDefinition, MappingDirection, ParameterMapping,
        PlanningMode, ProcessTaskDefinition, TaskComposition, TaskType,
    };
    use crate::definition::{
        CaseFileItemDefinition, EventListenerDefinition, Multiplicity, PlanItemControl,
        PlanItemDefinition, Rule,
    };
    use crate::expression::{Expression, ExpressionLanguage};
    use crate::ids::SentryId;

    #[test]
    fn good_case_validates() {
        assert_eq!(good_case().validate(), Ok(()));
    }

    #[test]
    fn case_definition_roundtrips_through_json() {
        let case = good_case();
        let json = serde_json::to_string(&case).unwrap();
        let back: CaseDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(back, case);
    }

    #[test]
    fn rejects_missing_case_plan_root() {
        let mut case = good_case();
        case.plan_model.id = PlanItemDefinitionId::new("nope");
        assert_eq!(
            case.validate(),
            Err(DefinitionError::CasePlanRootMissing {
                plan_item_id: "nope".to_owned()
            })
        );
    }

    #[test]
    fn rejects_non_stage_case_plan_root() {
        let mut case = good_case();
        let mut task = task_item("task_as_root");
        task.id = PlanItemDefinitionId::new("root");
        case.plan_model.plan_items.insert(task.id.clone(), task);
        assert_eq!(
            case.validate(),
            Err(DefinitionError::CasePlanRootNotStage {
                plan_item_id: "root".to_owned()
            })
        );
    }

    #[test]
    fn rejects_unknown_stage_child() {
        let mut case = good_case();
        case.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("root"),
            stage_item("root", &["ghost"]),
        );
        assert_eq!(
            case.validate(),
            Err(DefinitionError::UnknownStageChild {
                stage_id: "root".to_owned(),
                child_id: "ghost".to_owned()
            })
        );
    }

    #[test]
    fn rejects_stage_cycle() {
        let mut case = good_case();
        case.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("root"),
            stage_item("root", &["s_a"]),
        );
        case.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("s_a"),
            stage_item("s_a", &["root"]),
        );
        let err = case.validate().unwrap_err();
        assert_eq!(
            err,
            DefinitionError::StageCycle {
                item_ids: vec!["root".to_owned(), "s_a".to_owned(), "root".to_owned()]
            }
        );
    }

    #[test]
    fn rejects_self_referencing_stage() {
        let mut case = good_case();
        case.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("root"),
            stage_item("root", &["root"]),
        );
        let err = case.validate().unwrap_err();
        assert!(matches!(err, DefinitionError::StageCycle { .. }));
    }

    #[test]
    fn rejects_unknown_criterion_sentry() {
        let mut case = good_case();
        let mut milestone = milestone_item("milestone_1", "crit_x", "sentry_ghost");
        milestone.id = PlanItemDefinitionId::new("milestone_1");
        case.plan_model
            .plan_items
            .insert(PlanItemDefinitionId::new("milestone_1"), milestone);
        assert_eq!(
            case.validate(),
            Err(DefinitionError::UnknownCriterionSentry {
                plan_item_id: "milestone_1".to_owned(),
                criterion_id: "crit_x".to_owned(),
                sentry_id: "sentry_ghost".to_owned()
            })
        );
    }

    #[test]
    fn rejects_unknown_on_part_plan_item() {
        let mut case = good_case();
        let sentry = Sentry {
            id: SentryId::new("sentry_bad"),
            on_parts: vec![OnPart::PlanItem {
                source: PlanItemDefinitionId::new("ghost"),
                event: PlanItemTransition::Start,
            }],
            if_part: None,
        };
        case.plan_model
            .sentries
            .insert(SentryId::new("sentry_bad"), sentry);
        assert_eq!(
            case.validate(),
            Err(DefinitionError::UnknownOnPartPlanItem {
                sentry_id: "sentry_bad".to_owned(),
                plan_item_id: "ghost".to_owned()
            })
        );
    }

    #[test]
    fn rejects_unknown_on_part_case_file_item() {
        let mut case = good_case();
        let sentry = Sentry {
            id: SentryId::new("sentry_bad"),
            on_parts: vec![OnPart::CaseFileItem {
                source: CaseFileItemId::new("ghost"),
                transition: CaseFileItemTransition::Create,
            }],
            if_part: None,
        };
        case.plan_model
            .sentries
            .insert(SentryId::new("sentry_bad"), sentry);
        assert_eq!(
            case.validate(),
            Err(DefinitionError::UnknownOnPartCaseFileItem {
                sentry_id: "sentry_bad".to_owned(),
                case_file_item_id: "ghost".to_owned()
            })
        );
    }

    #[test]
    fn rejects_unknown_case_file_child() {
        let mut case = good_case();
        let cfi = case
            .case_file_model
            .items
            .get_mut(&CaseFileItemId::new("cfi_1"))
            .unwrap();
        cfi.children = vec![CaseFileItemId::new("ghost")];
        assert_eq!(
            case.validate(),
            Err(DefinitionError::UnknownCaseFileChild {
                parent_id: "cfi_1".to_owned(),
                child_id: "ghost".to_owned()
            })
        );
    }

    #[test]
    fn rejects_case_file_cycle() {
        let mut case = good_case();
        let cfi = case
            .case_file_model
            .items
            .get_mut(&CaseFileItemId::new("cfi_1"))
            .unwrap();
        cfi.children = vec![CaseFileItemId::new("cfi_1")];
        let err = case.validate().unwrap_err();
        assert!(matches!(err, DefinitionError::CaseFileCycle { .. }));
    }

    #[test]
    fn rejects_unknown_root_case_file_item() {
        let mut case = good_case();
        case.case_file_model.children = vec![CaseFileItemId::new("ghost")];
        assert_eq!(
            case.validate(),
            Err(DefinitionError::UnknownCaseFileChild {
                parent_id: "<root>".to_owned(),
                child_id: "ghost".to_owned()
            })
        );
    }

    #[test]
    fn rejects_unknown_role() {
        let mut case = good_case();
        let mut task = task_item("task_1");
        if let PlanItemKind::Task(task_def) = &mut task.kind {
            task_def.required_role = Some(RoleId::new("ghost"));
        }
        case.plan_model.plan_items.insert(task.id.clone(), task);
        assert_eq!(
            case.validate(),
            Err(DefinitionError::UnknownRole {
                plan_item_id: "task_1".to_owned(),
                role_id: "ghost".to_owned()
            })
        );
    }

    #[test]
    fn rejects_manual_activation_rule_on_milestone() {
        let mut case = good_case();
        let mut milestone = milestone_item("milestone_1", "crit_1", "sentry_1");
        milestone.control = Some(PlanItemControl {
            manual_activation_rule: Some(Rule { condition: None }),
            ..Default::default()
        });
        case.plan_model
            .plan_items
            .insert(milestone.id.clone(), milestone);
        assert_eq!(
            case.validate(),
            Err(DefinitionError::ForbiddenRule {
                plan_item_id: "milestone_1".to_owned(),
                rule: "manual_activation_rule",
            })
        );
    }

    #[test]
    fn rejects_any_rule_on_event_listener() {
        for (rule, name) in [
            (
                PlanItemControl {
                    manual_activation_rule: Some(Rule { condition: None }),
                    ..Default::default()
                },
                "manual_activation_rule",
            ),
            (
                PlanItemControl {
                    required_rule: Some(Rule { condition: None }),
                    ..Default::default()
                },
                "required_rule",
            ),
            (
                PlanItemControl {
                    repetition_rule: Some(Rule { condition: None }),
                    ..Default::default()
                },
                "repetition_rule",
            ),
        ] {
            let mut case = good_case();
            let mut listener = task_item("listener_1");
            listener.id = PlanItemDefinitionId::new("listener_1");
            listener.kind = PlanItemKind::EventListener(EventListenerDefinition::User);
            listener.control = Some(rule);
            case.plan_model
                .plan_items
                .insert(listener.id.clone(), listener);
            assert_eq!(
                case.validate(),
                Err(DefinitionError::ForbiddenRule {
                    plan_item_id: "listener_1".to_owned(),
                    rule: name,
                })
            );
        }
    }

    #[test]
    fn rejects_repetition_rule_without_on_part_entry_sentry() {
        let mut case = good_case();
        // `sentry_1` has one on-part, so attaching repetition via it is legal;
        // the violation is an entry criterion whose sentry has no on-parts.
        case.plan_model.sentries.insert(
            SentryId::new("sentry_if_only"),
            Sentry {
                id: SentryId::new("sentry_if_only"),
                on_parts: Vec::new(),
                if_part: Some(Expression::parse(ExpressionLanguage::Feel, "true").unwrap()),
            },
        );
        let mut task = task_item("task_1");
        task.entry_criteria = vec![criterion("crit_if_only", "sentry_if_only")];
        task.control = Some(PlanItemControl {
            repetition_rule: Some(Rule { condition: None }),
            ..Default::default()
        });
        case.plan_model.plan_items.insert(task.id.clone(), task);
        assert_eq!(
            case.validate(),
            Err(DefinitionError::RepetitionRuleNeedsOnPartEntry {
                plan_item_id: "task_1".to_owned(),
            })
        );
    }

    #[test]
    fn accepts_repetition_rule_with_on_part_entry_or_without_entry_criteria() {
        // With an entry criterion whose sentry has an on-part: legal.
        let mut case = good_case();
        let mut task = task_item("task_1");
        task.entry_criteria = vec![criterion("crit_on_part", "sentry_1")];
        task.control = Some(PlanItemControl {
            repetition_rule: Some(Rule { condition: None }),
            ..Default::default()
        });
        case.plan_model.plan_items.insert(task.id.clone(), task);
        assert_eq!(case.validate(), Ok(()));

        // With no entry criteria at all: legal.
        let mut case = good_case();
        let mut task = task_item("task_1");
        task.control = Some(PlanItemControl {
            repetition_rule: Some(Rule { condition: None }),
            ..Default::default()
        });
        case.plan_model.plan_items.insert(task.id.clone(), task);
        assert_eq!(case.validate(), Ok(()));
    }

    #[test]
    fn shared_case_file_subtree_is_not_a_cycle() {
        let mut case = good_case();
        let shared = CaseFileItemDefinition {
            id: CaseFileItemId::new("shared"),
            name: "Shared".to_owned(),
            multiplicity: Multiplicity::ZeroOrMore,
            children: Vec::new(),
            properties: Vec::new(),
        };
        case.case_file_model
            .items
            .insert(CaseFileItemId::new("shared"), shared);
        let cfi = case
            .case_file_model
            .items
            .get_mut(&CaseFileItemId::new("cfi_1"))
            .unwrap();
        cfi.children = vec![CaseFileItemId::new("shared")];
        case.case_file_model.children =
            vec![CaseFileItemId::new("cfi_1"), CaseFileItemId::new("shared")];
        assert_eq!(case.validate(), Ok(()));
    }

    fn listener_item(id: &str, listener: EventListenerDefinition) -> PlanItemDefinition {
        PlanItemDefinition {
            id: PlanItemDefinitionId::new(id),
            name: id.to_owned(),
            kind: PlanItemKind::EventListener(listener),
            entry_criteria: Vec::new(),
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    #[test]
    fn rejects_entry_criteria_on_event_listener() {
        // Table 5.24: a plan item defined by an EventListener MUST NOT have
        // entry criteria — its `occur` is driven by the listened-for event,
        // not by sentries.
        let mut case = good_case();
        let mut listener = listener_item("listener_1", EventListenerDefinition::User);
        listener.entry_criteria = vec![criterion("crit_1", "sentry_1")];
        case.plan_model
            .plan_items
            .insert(listener.id.clone(), listener);
        assert_eq!(
            case.validate(),
            Err(DefinitionError::ForbiddenCriteria {
                plan_item_id: "listener_1".to_owned(),
                criterion_kind: "entry",
                plan_item_kind: "event listener",
            })
        );
    }

    #[test]
    fn rejects_exit_criteria_on_event_listener_and_milestone() {
        // Table 5.24: exit criteria are forbidden on plan items defined by
        // an EventListener or a Milestone.
        let mut case = good_case();
        let mut listener = listener_item("listener_1", EventListenerDefinition::User);
        listener.exit_criteria = vec![criterion("crit_1", "sentry_1")];
        case.plan_model
            .plan_items
            .insert(listener.id.clone(), listener);
        assert_eq!(
            case.validate(),
            Err(DefinitionError::ForbiddenCriteria {
                plan_item_id: "listener_1".to_owned(),
                criterion_kind: "exit",
                plan_item_kind: "event listener",
            })
        );

        let mut case = good_case();
        let mut milestone = milestone_item("milestone_1", "crit_1", "sentry_1");
        milestone.exit_criteria = vec![criterion("crit_2", "sentry_1")];
        case.plan_model
            .plan_items
            .insert(milestone.id.clone(), milestone);
        assert_eq!(
            case.validate(),
            Err(DefinitionError::ForbiddenCriteria {
                plan_item_id: "milestone_1".to_owned(),
                criterion_kind: "exit",
                plan_item_kind: "milestone",
            })
        );
    }

    #[test]
    fn timer_listener_needs_a_duration_and_a_user_listener_may_lack_one() {
        // A Timer event listener must carry an ISO-8601 duration (M2c
        // requirement, see DESIGN.md); a User listener has no duration.
        let mut case = good_case();
        let listener = listener_item(
            "timer_1",
            EventListenerDefinition::Timer { duration_iso: None },
        );
        case.plan_model
            .plan_items
            .insert(listener.id.clone(), listener);
        assert_eq!(
            case.validate(),
            Err(DefinitionError::TimerDurationMissing {
                plan_item_id: "timer_1".to_owned(),
            })
        );

        let mut case = good_case();
        let timer = listener_item(
            "timer_1",
            EventListenerDefinition::Timer {
                duration_iso: Some("PT72H".to_owned()),
            },
        );
        case.plan_model.plan_items.insert(timer.id.clone(), timer);
        let user = listener_item("listener_1", EventListenerDefinition::User);
        case.plan_model.plan_items.insert(user.id.clone(), user);
        assert_eq!(case.validate(), Ok(()));
    }

    fn composition_task(
        id: &str,
        task_type: TaskType,
        composition: Option<TaskComposition>,
    ) -> PlanItemDefinition {
        PlanItemDefinition {
            id: PlanItemDefinitionId::new(id),
            name: id.to_owned(),
            kind: PlanItemKind::Task(TaskDefinition {
                task_type,
                required_role: None,
                planning_mode: PlanningMode::None,
                composition,
            }),
            entry_criteria: Vec::new(),
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    fn mapping(
        direction: MappingDirection,
        parameter: &str,
        case_file_item: &str,
    ) -> ParameterMapping {
        ParameterMapping {
            direction,
            parameter: parameter.to_owned(),
            case_file_item: CaseFileItemId::new(case_file_item),
            transformation: None,
        }
    }

    #[test]
    fn external_tasks_require_a_composition_of_the_matching_kind() {
        // Missing composition payload on an external task type.
        let mut case = good_case();
        case.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("pt_1"),
            composition_task("pt_1", TaskType::Process, None),
        );
        assert_eq!(
            case.validate(),
            Err(DefinitionError::MissingComposition {
                plan_item_id: "pt_1".to_owned(),
                task_type: "Process".to_owned(),
            })
        );

        // A User task must not carry a composition payload.
        let mut case = good_case();
        case.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("ut_1"),
            composition_task(
                "ut_1",
                TaskType::User,
                Some(TaskComposition::Process(ProcessTaskDefinition {
                    process_ref: None,
                    is_blocking: true,
                    mappings: Vec::new(),
                })),
            ),
        );
        assert_eq!(
            case.validate(),
            Err(DefinitionError::UnexpectedComposition {
                plan_item_id: "ut_1".to_owned(),
                task_type: "User".to_owned(),
            })
        );

        // A Decision task carrying a Case composition payload.
        let mut case = good_case();
        case.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("dt_1"),
            composition_task(
                "dt_1",
                TaskType::Decision,
                Some(TaskComposition::Case(CaseTaskDefinition {
                    case_ref: None,
                    is_blocking: true,
                    mappings: Vec::new(),
                })),
            ),
        );
        assert_eq!(
            case.validate(),
            Err(DefinitionError::CompositionKindMismatch {
                plan_item_id: "dt_1".to_owned(),
                task_type: "Decision".to_owned(),
                composition_kind: "Case".to_owned(),
            })
        );
    }

    #[test]
    fn mapping_case_file_item_references_must_resolve() {
        let mut case = good_case();
        case.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("ct_1"),
            composition_task(
                "ct_1",
                TaskType::CaseTask,
                Some(TaskComposition::Case(CaseTaskDefinition {
                    case_ref: Some("child_case".to_owned()),
                    is_blocking: true,
                    mappings: vec![mapping(MappingDirection::Input, "doc", "ghost_cfi")],
                })),
            ),
        );
        assert_eq!(
            case.validate(),
            Err(DefinitionError::UnknownMappingCaseFileItem {
                plan_item_id: "ct_1".to_owned(),
                parameter: "doc".to_owned(),
                case_file_item_id: "ghost_cfi".to_owned(),
            })
        );
    }

    #[test]
    fn non_blocking_tasks_reject_output_mappings() {
        // Table 5.39: a non-blocking task MUST NOT have outputs.
        let mut case = good_case();
        case.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("pt_1"),
            composition_task(
                "pt_1",
                TaskType::Process,
                Some(TaskComposition::Process(ProcessTaskDefinition {
                    process_ref: Some("p1".to_owned()),
                    is_blocking: false,
                    mappings: vec![mapping(MappingDirection::Output, "result", "cfi_1")],
                })),
            ),
        );
        assert_eq!(
            case.validate(),
            Err(DefinitionError::NonBlockingTaskHasOutputMapping {
                plan_item_id: "pt_1".to_owned(),
                parameter: "result".to_owned(),
            })
        );

        // Input mappings are fine on non-blocking tasks...
        let mut case = good_case();
        case.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("pt_1"),
            composition_task(
                "pt_1",
                TaskType::Process,
                Some(TaskComposition::Process(ProcessTaskDefinition {
                    process_ref: Some("p1".to_owned()),
                    is_blocking: false,
                    mappings: vec![mapping(MappingDirection::Input, "doc", "cfi_1")],
                })),
            ),
        );
        assert_eq!(case.validate(), Ok(()));
    }

    #[test]
    fn valid_composed_tasks_validate() {
        // A blocking Decision task with input and output mappings whose
        // references resolve (output mappings need a blocking task).
        let mut case = good_case();
        case.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("dt_1"),
            composition_task(
                "dt_1",
                TaskType::Decision,
                Some(TaskComposition::Decision(DecisionTaskDefinition {
                    decision_ref: Some("eligibility".to_owned()),
                    is_blocking: true,
                    mappings: vec![
                        mapping(MappingDirection::Input, "doc", "cfi_1"),
                        mapping(MappingDirection::Output, "verdict", "cfi_1"),
                    ],
                })),
            ),
        );
        assert_eq!(case.validate(), Ok(()));
    }

    #[test]
    fn flat_maps_serialize_as_json_objects_keyed_by_id() {
        let case = good_case();
        let json = serde_json::to_string(&case).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value["plan_model"]["sentries"]["sentry_1"].is_object());
        assert!(value["plan_model"]["plan_items"]["task_1"].is_object());
        assert!(value["roles"]["claimant"].is_object());
    }
}
