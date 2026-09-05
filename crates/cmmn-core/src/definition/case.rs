//! The case definition: root of the static model.

use indexmap::IndexMap;

use crate::definition::DefinitionError;
use crate::definition::case_file::CaseFileModel;
use crate::definition::plan::CasePlanModel;
use crate::definition::plan_item::PlanItemKind;
use crate::definition::role::Role;
use crate::definition::sentry::OnPart;
use crate::ids::{CaseDefinitionId, CaseFileItemId, PlanItemDefinitionId, RoleId};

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
    /// on-part references, and task role references.
    pub fn validate(&self) -> Result<(), DefinitionError> {
        self.validate_plan()?;
        self.validate_sentries()?;
        self.validate_case_file()?;
        self.validate_roles()?;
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
            }),
            entry_criteria: Vec::new(),
            exit_criteria: Vec::new(),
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
mod tests {
    use super::test_support::*;
    use super::*;
    use crate::definition::sentry::{CaseFileItemTransition, PlanItemTransition, Sentry};
    use crate::definition::{CaseFileItemDefinition, Multiplicity};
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
