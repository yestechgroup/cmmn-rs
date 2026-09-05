//! Stage definitions.

use crate::ids::PlanItemDefinitionId;

/// Definition of a stage plan item.
///
/// Stages are the only plan item kind that may contain children; the
/// children are references into [`crate::definition::CasePlanModel::plan_items`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StageDefinition {
    /// Identifiers of the child plan item definitions.
    pub children: Vec<PlanItemDefinitionId>,
    /// Whether the stage completes automatically when its required children are done.
    pub auto_complete: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_through_json() {
        let stage = StageDefinition {
            children: vec![
                PlanItemDefinitionId::new("task_1"),
                PlanItemDefinitionId::new("stage_1"),
            ],
            auto_complete: true,
        };
        let json = serde_json::to_string(&stage).unwrap();
        let back: StageDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(back, stage);
    }
}
