//! Planning tables and discretionary items (CMMN 1.1 §5.4.9 PlanningTable,
//! §5.4.9.1 TableItem, §5.4.9.2 DiscretionaryItem, §5.4.9.3
//! ApplicabilityRule; runtime semantics §8.7 Planning, Table 8.13).

use crate::expression::Expression;
use crate::ids::{
    ApplicabilityRuleId, DiscretionaryItemId, PlanItemDefinitionId, PlanningTableId, RoleId,
};

/// An applicability rule: a FEEL condition over the case file deciding
/// whether a table item is plan-able at the current point in time
/// (§5.4.9.3, Table 5.38). A rule with no condition is always TRUE.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ApplicabilityRule {
    /// Unique identifier within the case definition.
    pub id: ApplicabilityRuleId,
    /// Human-readable name.
    pub name: String,
    /// The FEEL condition; `None` means the rule is always TRUE.
    pub condition: Option<Expression>,
}

/// A discretionary item: a plan item definition a case worker can plan into
/// an instance of the owning stage or human task at runtime (§5.4.9.2,
/// Table 5.37).
///
/// M2b scope: `definition_ref` MUST resolve to a **Task** definition.
/// Discretionary *stages* (which would require instantiating a whole
/// subtree on plan) are deferred — see DESIGN.md "Discretionary planning".
/// A planned occurrence follows the referenced definition's entry criteria
/// and behavior rules.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DiscretionaryItem {
    /// Unique identifier within the case definition.
    pub id: DiscretionaryItemId,
    /// Human-readable name shown in the planning table.
    pub name: String,
    /// The Task definition whose instances are created when planned.
    pub definition_ref: PlanItemDefinitionId,
    /// Roles authorized to plan this item (Table 5.36); empty = any role.
    pub authorized_roles: Vec<RoleId>,
    /// Applicability rules that must all hold (Table 5.36); empty = none.
    pub applicability_rules: Vec<ApplicabilityRuleId>,
}

/// Where a planning table is attached (§5.4.9: the context for planning is a
/// Stage instance or a HumanTask instance).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum PlanningTableContext {
    /// The table of a stage definition (including the case plan model, which
    /// is itself a stage).
    Stage(PlanItemDefinitionId),
    /// The table of a human (User) task definition. Items planned through it
    /// are instantiated into the stage instance that contains the human task
    /// instance (§8.7).
    HumanTask(PlanItemDefinitionId),
}

/// A planning table (§5.4.9, Table 5.35): the discretionary items a case
/// worker may plan into an instance of its context.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlanningTable {
    /// Unique identifier within the case definition.
    pub id: PlanningTableId,
    /// Human-readable name.
    pub name: String,
    /// The stage or human task this table belongs to.
    pub context: PlanningTableContext,
    /// The discretionary items offered for planning, in presentation order.
    pub items: Vec<DiscretionaryItemId>,
    /// Applicability rules of the table itself (Table 5.36); empty = none.
    pub applicability_rules: Vec<ApplicabilityRuleId>,
    /// Roles authorized to plan through this table; empty = any role.
    pub authorized_roles: Vec<RoleId>,
}
