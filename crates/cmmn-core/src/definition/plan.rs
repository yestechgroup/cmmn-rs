//! The case plan model: root stage holding all plan items, sentries, and
//! planning tables.

use indexmap::IndexMap;

use crate::definition::plan_item::PlanItemDefinition;
use crate::definition::planning::{ApplicabilityRule, DiscretionaryItem, PlanningTable};
use crate::definition::sentry::Sentry;
use crate::ids::{
    ApplicabilityRuleId, DiscretionaryItemId, PlanItemDefinitionId, PlanningTableId, SentryId,
};

/// The case plan model, acting as the root stage of the case.
///
/// Plan items, sentries, planning tables, and discretionary items are stored
/// flat; nested stages reference their children by identifier and planning
/// tables reference their stage/human task through
/// [`PlanningTable::context`].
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
    /// All planning tables of the case (§5.4.9).
    #[serde(default)]
    pub planning_tables: IndexMap<PlanningTableId, PlanningTable>,
    /// All discretionary items of the case (§5.4.9.2).
    #[serde(default)]
    pub discretionary_items: IndexMap<DiscretionaryItemId, DiscretionaryItem>,
    /// All applicability rules of the case (§5.4.9.3).
    #[serde(default)]
    pub applicability_rules: IndexMap<ApplicabilityRuleId, ApplicabilityRule>,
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
            planning_tables: IndexMap::new(),
            discretionary_items: IndexMap::new(),
            applicability_rules: IndexMap::new(),
            auto_complete: true,
        };
        let json = serde_json::to_string(&model).unwrap();
        let back: CasePlanModel = serde_json::from_str(&json).unwrap();
        assert_eq!(back, model);
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["auto_complete"], serde_json::Value::Bool(true));
    }
}
