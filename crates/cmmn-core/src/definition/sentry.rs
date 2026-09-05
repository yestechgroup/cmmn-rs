//! Sentry definitions: on-parts plus an optional if-part.

use crate::expression::Expression;
use crate::ids::{CaseFileItemId, PlanItemDefinitionId, SentryId};

/// A sentry: a conjunction of on-parts and an optional if-part expression.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Sentry {
    /// Unique identifier within the case definition.
    pub id: SentryId,
    /// The events this sentry reacts to.
    pub on_parts: Vec<OnPart>,
    /// Optional boolean condition (FEEL) that must also hold.
    pub if_part: Option<Expression>,
}

/// One on-part of a [`Sentry`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum OnPart {
    /// Reacts to a standard event of a plan item.
    PlanItem {
        /// The watched plan item definition.
        source: PlanItemDefinitionId,
        /// The watched standard event.
        event: PlanItemTransition,
    },
    /// Reacts to a transition of a case file item.
    CaseFileItem {
        /// The watched case file item definition.
        source: CaseFileItemId,
        /// The watched transition.
        transition: CaseFileItemTransition,
    },
}

/// The standard transitions of a plan item (CMMN 1.1 Table 5.31; XSD
/// `PlanItemTransition` — all 17 values).
///
/// These double as the observable "standard events" matched by
/// [`OnPart::PlanItem`] and as the engine-internal transition labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum PlanItemTransition {
    /// Case plan model only: `{Completed, Terminated, Failed, Suspended}` → `Closed`.
    Close,
    /// Case plan model/Stage/Task: `Active` → `Completed`.
    Complete,
    /// Ø → `Available` (plan items) / Ø → `Active` (case plan model).
    Create,
    /// Stage/Task: `Enabled` → `Disabled`.
    Disable,
    /// Stage/Task: `Available` → `Enabled`.
    Enable,
    /// Stage/Task: any of `{Available, Enabled, Disabled, Active, Suspended, Failed}` → `Terminated`.
    Exit,
    /// Stage/Task: `Active` → `Failed`.
    Fault,
    /// Stage/Task: `Enabled` → `Active` (case worker decision).
    ManualStart,
    /// EventListener/Milestone: `Available` → `Completed`.
    Occur,
    /// Stage/Task: `Suspended` → the state held before suspension.
    ParentResume,
    /// Stage/Task: `{Available, Enabled, Disabled, Active}` → `Suspended`.
    ParentSuspend,
    /// Case plan model: → `Active`; plan item: `Failed` → `Active`.
    Reactivate,
    /// Stage/Task: `Disabled` → `Enabled`.
    Reenable,
    /// Stage/Task: `Suspended` → `Active`; EventListener/Milestone: `Suspended` → `Available`.
    Resume,
    /// Stage/Task: `Available` → `Active`.
    Start,
    /// Case plan model/Stage/Task: `Active` → `Suspended`; EventListener/Milestone: `Available` → `Suspended`.
    Suspend,
    /// Case plan model/Stage/Task: `Active` → `Terminated`; EventListener/Milestone: `Available` → `Terminated`.
    Terminate,
}

/// The transitions a case file item can undergo (CMMN 1.1 Table 5.29; XSD
/// `CaseFileItemTransition` — all 8 values).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum CaseFileItemTransition {
    /// The item instance was created (Ø → `Available`).
    Create,
    /// A property of the item was updated (`Available` → `Available`).
    Update,
    /// The item was deleted (`Available` → `Discarded`, terminal).
    Delete,
    /// The item content was replaced (`Available` → `Available`).
    Replace,
    /// A child case file item was added to `children` (state unchanged).
    AddChild,
    /// A child case file item was removed from `children` (state unchanged).
    RemoveChild,
    /// An entry was added to `targetRefs` (state unchanged).
    AddReference,
    /// An entry was removed from `targetRefs` (state unchanged).
    RemoveReference,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expression::ExpressionLanguage;

    #[test]
    fn roundtrips_through_json_without_ast() {
        let sentry = Sentry {
            id: SentryId::new("sentry_1"),
            on_parts: vec![
                OnPart::PlanItem {
                    source: PlanItemDefinitionId::new("task_1"),
                    event: PlanItemTransition::Complete,
                },
                OnPart::CaseFileItem {
                    source: CaseFileItemId::new("cfi_1"),
                    transition: CaseFileItemTransition::Update,
                },
            ],
            if_part: Some(Expression::parse(ExpressionLanguage::Feel, "true").unwrap()),
        };
        let json = serde_json::to_string(&sentry).unwrap();
        assert!(!json.contains("ast"));
        let back: Sentry = serde_json::from_str(&json).unwrap();
        assert_eq!(back.id, sentry.id);
        assert_eq!(back.on_parts, sentry.on_parts);
        assert_eq!(back.if_part.as_ref().unwrap().source, "true");
    }

    #[test]
    fn transitions_serialize_as_strings() {
        let json = serde_json::to_string(&PlanItemTransition::ManualStart).unwrap();
        assert_eq!(json, "\"ManualStart\"");
        let json = serde_json::to_string(&CaseFileItemTransition::Replace).unwrap();
        assert_eq!(json, "\"Replace\"");
    }

    #[test]
    fn plan_item_transition_covers_all_seventeen_xsd_values() {
        let values = [
            PlanItemTransition::Close,
            PlanItemTransition::Complete,
            PlanItemTransition::Create,
            PlanItemTransition::Disable,
            PlanItemTransition::Enable,
            PlanItemTransition::Exit,
            PlanItemTransition::Fault,
            PlanItemTransition::ManualStart,
            PlanItemTransition::Occur,
            PlanItemTransition::ParentResume,
            PlanItemTransition::ParentSuspend,
            PlanItemTransition::Reactivate,
            PlanItemTransition::Reenable,
            PlanItemTransition::Resume,
            PlanItemTransition::Start,
            PlanItemTransition::Suspend,
            PlanItemTransition::Terminate,
        ];
        assert_eq!(values.len(), 17);
        let serialized: Vec<String> = values
            .iter()
            .map(|value| serde_json::to_string(value).unwrap())
            .collect();
        let mut unique = serialized.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 17);
    }

    #[test]
    fn case_file_item_transition_covers_all_eight_xsd_values() {
        let values = [
            CaseFileItemTransition::Create,
            CaseFileItemTransition::Update,
            CaseFileItemTransition::Replace,
            CaseFileItemTransition::Delete,
            CaseFileItemTransition::AddChild,
            CaseFileItemTransition::RemoveChild,
            CaseFileItemTransition::AddReference,
            CaseFileItemTransition::RemoveReference,
        ];
        assert_eq!(values.len(), 8);
        let serialized: Vec<String> = values
            .iter()
            .map(|value| serde_json::to_string(value).unwrap())
            .collect();
        let mut unique = serialized.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 8);
    }
}
