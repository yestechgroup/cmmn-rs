//! Plan item definitions and their kinds.

use crate::definition::event_listener::EventListenerDefinition;
use crate::definition::milestone::MilestoneDefinition;
use crate::definition::stage::StageDefinition;
use crate::definition::task::TaskDefinition;
use crate::ids::{CriterionId, PlanItemDefinitionId, SentryId};

/// A plan item definition: a task, stage, milestone, or event listener
/// appearing in the case plan.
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
}
