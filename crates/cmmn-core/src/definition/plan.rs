//! The case plan model: root stage holding all plan items and sentries.

use indexmap::IndexMap;

use crate::definition::plan_item::PlanItemDefinition;
use crate::definition::sentry::Sentry;
use crate::ids::{PlanItemDefinitionId, SentryId};

/// The case plan model, acting as the root stage of the case.
///
/// Plan items and sentries are stored flat; nested stages reference their
/// children by identifier.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CasePlanModel {
    /// Identifier of the plan item definition behaving as the root stage.
    pub id: PlanItemDefinitionId,
    /// Human-readable name.
    pub name: String,
    /// All plan item definitions of the case, including nested stage children.
    pub plan_items: IndexMap<PlanItemDefinitionId, PlanItemDefinition>,
    /// All sentries of the case.
    pub sentries: IndexMap<SentryId, Sentry>,
    /// Whether the case completes automatically when its required items are done.
    pub auto_complete: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_through_json() {
        let model = CasePlanModel {
            id: PlanItemDefinitionId::new("root"),
            name: "Plan".to_owned(),
            plan_items: IndexMap::new(),
            sentries: IndexMap::new(),
            auto_complete: true,
        };
        let json = serde_json::to_string(&model).unwrap();
        let back: CasePlanModel = serde_json::from_str(&json).unwrap();
        assert_eq!(back, model);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["auto_complete"], serde_json::Value::Bool(true));
    }
}
