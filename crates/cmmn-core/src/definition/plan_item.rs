//! Plan item definitions, their behavior rules (CMMN 1.1 Table 5.51), and
//! their kinds.

use crate::definition::event_listener::EventListenerDefinition;
use crate::definition::milestone::MilestoneDefinition;
use crate::definition::stage::StageDefinition;
use crate::definition::task::TaskDefinition;
use crate::expression::Expression;
use crate::ids::{CriterionId, PlanItemDefinitionId, SentryId};

/// A behavior rule (CMMN 1.1 §5.4.11): an optional boolean condition
/// evaluated by the engine against the case file.
///
/// Core only stores rules; evaluation lives in `cmmn-engine` (which owns the
/// case-file → FEEL scope projection). A rule whose `condition` is `None` is
/// always TRUE.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Rule {
    /// The boolean condition (FEEL); `None` means always TRUE.
    pub condition: Option<Expression>,
}

/// Plan item controls (CMMN 1.1 §5.4.11, Table 5.51): the manual-activation,
/// required, and repetition rules of a plan item.
///
/// Defaults when a rule is absent (Table 5.51, verified): manual activation
/// TRUE, required FALSE, repetition FALSE. Applicability (Table 5.55): all
/// three rules are N/A for event listeners, and the manual activation rule is
/// N/A for milestones — enforced by
/// [`crate::definition::DefinitionError::ForbiddenRule`] during validation.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct PlanItemControl {
    /// Under which conditions a Task/Stage, once its entry criterion fires,
    /// moves to `Enabled` (TRUE) instead of directly to `Active` (FALSE).
    /// Absent = default TRUE.
    pub manual_activation_rule: Option<Rule>,
    /// Under which conditions the item must settle before its parent stage
    /// can complete. Absent = default FALSE.
    pub required_rule: Option<Rule>,
    /// Under which conditions the item is repeated. Absent = default FALSE.
    pub repetition_rule: Option<Rule>,
}

impl PlanItemControl {
    /// Whether at least one rule is configured (Table 5.51: "A
    /// PlanItemControl MUST contain at least one repetitionRule or one
    /// requiredRule or one manualActivationRule").
    pub fn is_empty(&self) -> bool {
        self.manual_activation_rule.is_none()
            && self.required_rule.is_none()
            && self.repetition_rule.is_none()
    }
}

/// A plan item definition: a task, stage, milestone, or event listener
/// appearing in the case plan.
///
/// The root case plan model also carries its plan-item-level control here:
/// in the XSD the `casePlanModel` is a `tStage` whose controls ride on its
/// `planItem` wrapper's `itemControl`, and in this IR the root stage *is* a
/// [`PlanItemDefinition`] entry of [`crate::definition::CasePlanModel`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlanItemDefinition {
    /// Unique identifier within the case definition.
    pub id: PlanItemDefinitionId,
    /// Human-readable name.
    pub name: String,
    /// The kind of plan item, carrying its type-specific definition.
    pub kind: PlanItemKind,
    /// Entry criteria, each referencing a sentry.
    pub entry_criteria: Vec<Criterion>,
    /// Exit criteria, each referencing a sentry.
    pub exit_criteria: Vec<Criterion>,
    /// Optional behavior rules (Table 5.51); `None` means all defaults apply.
    pub control: Option<PlanItemControl>,
}

/// The kind of a [`PlanItemDefinition`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum PlanItemKind {
    /// A task of a specific [`crate::definition::task::TaskType`].
    Task(TaskDefinition),
    /// A stage: the only kind that may contain child plan items.
    Stage(StageDefinition),
    /// A milestone achieved when its entry criteria are satisfied.
    Milestone(MilestoneDefinition),
    /// An event listener.
    EventListener(EventListenerDefinition),
}

/// Entry or exit criterion referencing a sentry.
///
/// Whether it is an entry or exit criterion is conveyed by which `Vec`
/// of [`PlanItemDefinition`] it is stored in.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Criterion {
    /// Unique identifier within the case definition.
    pub id: CriterionId,
    /// The referenced sentry.
    pub sentry_ref: SentryId,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn criterion_roundtrips_through_json() {
        let criterion = Criterion {
            id: CriterionId::new("crit_1"),
            sentry_ref: SentryId::new("sentry_1"),
        };
        let json = serde_json::to_string(&criterion).unwrap();
        assert_eq!(json, r#"{"id":"crit_1","sentry_ref":"sentry_1"}"#);
        let back: Criterion = serde_json::from_str(&json).unwrap();
        assert_eq!(back, criterion);
    }

    #[test]
    fn kind_serializes_externally_tagged() {
        let kind = PlanItemKind::Milestone(MilestoneDefinition {});
        let json = serde_json::to_string(&kind).unwrap();
        assert_eq!(json, r#"{"Milestone":{}}"#);
        let back: PlanItemKind = serde_json::from_str(&json).unwrap();
        assert_eq!(back, kind);
    }

    #[test]
    fn rule_serializes_with_null_condition_when_absent() {
        let json = serde_json::to_string(&Rule { condition: None }).unwrap();
        assert_eq!(json, r#"{"condition":null}"#);
        let back: Rule = serde_json::from_str(&json).unwrap();
        assert_eq!(back.condition, None);
    }

    #[test]
    fn control_roundtrips_through_json() {
        let control = PlanItemControl {
            manual_activation_rule: Some(Rule {
                condition: Some(
                    Expression::parse(
                        crate::expression::ExpressionLanguage::Feel,
                        "count(docs) > 0",
                    )
                    .unwrap(),
                ),
            }),
            required_rule: Some(Rule { condition: None }),
            repetition_rule: None,
        };
        let json = serde_json::to_string(&control).unwrap();
        assert_eq!(
            json,
            r#"{"manual_activation_rule":{"condition":{"language":"Feel","source":"count(docs) > 0"}},"required_rule":{"condition":null},"repetition_rule":null}"#
        );
        let back: PlanItemControl = serde_json::from_str(&json).unwrap();
        assert_eq!(back, control);
    }

    #[test]
    fn control_defaults_are_empty() {
        assert!(PlanItemControl::default().is_empty());
        let with_rule = PlanItemControl {
            repetition_rule: Some(Rule { condition: None }),
            ..Default::default()
        };
        assert!(!with_rule.is_empty());
    }
}
