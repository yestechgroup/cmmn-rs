//! Domain events emitted by the runtime.
//!
//! Every successful guarded transition appends a [`CaseEventRecord`] to the
//! [`crate::runtime::CaseInstance`] history with a monotonically increasing
//! sequence. The events double as the input of the engine's reactive loop
//! (DESIGN.md: the runtime state is a projection of the event stream).

use chrono::{DateTime, Utc};

use crate::definition::CaseFileItemTransition;
use crate::ids::{
    CaseFileItemId, CaseFileItemInstanceId, CaseId, DiscretionaryItemId, PlanItemDefinitionId,
    PlanItemInstanceId, SentryId,
};

/// A domain event of a running case.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum CaseEvent {
    /// The case instance was created and its outermost stage is `Active`.
    CaseStarted {
        /// The case instance.
        case_id: CaseId,
    },
    /// The case instance moved to `Suspended`.
    CaseSuspended {
        /// The case instance.
        case_id: CaseId,
    },
    /// The case instance moved back to `Active`.
    CaseResumed {
        /// The case instance.
        case_id: CaseId,
    },
    /// The case instance moved to `Completed` (semi-terminal).
    CaseCompleted {
        /// The case instance.
        case_id: CaseId,
    },
    /// The case instance moved to `Terminated` (terminal).
    CaseTerminated {
        /// The case instance.
        case_id: CaseId,
    },
    /// The case instance moved to `Failed` (semi-terminal).
    CaseFailed {
        /// The case instance.
        case_id: CaseId,
    },
    /// The case instance was re-activated from a semi-terminal or suspended state.
    CaseReactivated {
        /// The case instance.
        case_id: CaseId,
    },
    /// The case instance was administratively sealed in `Closed` (terminal).
    CaseClosed {
        /// The case instance.
        case_id: CaseId,
    },
    /// The outermost stage (case plan model) reached `Completed`.
    CasePlanCompleted {
        /// The case instance.
        case_id: CaseId,
    },
    /// A case file item instance underwent a [`CaseFileItemTransition`].
    CaseFileTransition {
        /// The case instance.
        case_id: CaseId,
        /// The case file item instance.
        item: CaseFileItemInstanceId,
        /// The case file item definition.
        definition: CaseFileItemId,
        /// The applied transition.
        transition: CaseFileItemTransition,
    },
    /// A plan item instance moved to `Enabled` (waiting for manual activation).
    PlanItemEnabled {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A plan item instance moved to `Active` (`start` or `manualStart`).
    PlanItemStarted {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A plan item instance moved to `Completed`.
    PlanItemCompleted {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A plan item instance moved to `Terminated` (`terminate` or `exit`).
    PlanItemTerminated {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A plan item instance moved to `Suspended` (`suspend` or `parentSuspend`).
    PlanItemSuspended {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A plan item instance left `Suspended` (`resume` or `parentResume`).
    PlanItemResumed {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A plan item instance moved to `Disabled`.
    PlanItemDisabled {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A disabled plan item instance moved back to `Enabled`.
    PlanItemReEnabled {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A plan item instance moved to `Failed`.
    PlanItemFaulted {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A milestone was achieved or an event listener consumed its event (`occur`).
    PlanItemOccurred {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A failed plan item instance was re-activated to `Active`.
    PlanItemReactivated {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A plan item instance was created in `Available` state (the `create`
    /// standard event, Table 5.31). Emitted for repetition successors; the
    /// initial instances created by
    /// [`crate::runtime::CaseInstance::start`] predate the history and are
    /// not re-announced.
    PlanItemCreated {
        /// The case instance.
        case_id: CaseId,
        /// The plan item instance.
        item: PlanItemInstanceId,
        /// The plan item definition.
        definition: PlanItemDefinitionId,
    },
    /// A sentry became TRUE (emitted by the engine's reactive loop).
    SentrySatisfied {
        /// The case instance.
        case_id: CaseId,
        /// The satisfied sentry.
        sentry: SentryId,
        /// The plan item definition owning the criterion that armed the sentry.
        plan_item: PlanItemDefinitionId,
    },
    /// An armed, fully accumulated, unconsumed criterion's sentry if-part
    /// evaluated FALSE (opt-in audit record, emitted by the engine only when
    /// built with unsatisfied-sentry recording; at most once per criterion
    /// per apply). It changes no state: the criterion stays armed and is
    /// re-evaluated later (§8.2.1).
    SentryNotSatisfied {
        /// The case instance.
        case_id: CaseId,
        /// The sentry whose if-part evaluated FALSE.
        sentry: SentryId,
        /// The plan item definition owning the evaluated criterion.
        plan_item: PlanItemDefinitionId,
    },
    /// A discretionary item was planned into a stage instance and its
    /// definition was instantiated (emitted by the engine; §8.7). The
    /// instance creation itself is recorded as
    /// [`CaseEvent::PlanItemCreated`].
    DiscretionaryItemPlanned {
        /// The case instance.
        case_id: CaseId,
        /// The planned discretionary item.
        item: DiscretionaryItemId,
        /// The plan item definition that was instantiated.
        definition: PlanItemDefinitionId,
        /// The newly created plan item instance.
        instance: PlanItemInstanceId,
        /// The stage instance the item was planned into.
        parent: PlanItemInstanceId,
    },
}

impl CaseEvent {
    /// The case instance this event belongs to.
    pub fn case_id(&self) -> &CaseId {
        match self {
            CaseEvent::CaseStarted { case_id }
            | CaseEvent::CaseSuspended { case_id }
            | CaseEvent::CaseResumed { case_id }
            | CaseEvent::CaseCompleted { case_id }
            | CaseEvent::CaseTerminated { case_id }
            | CaseEvent::CaseFailed { case_id }
            | CaseEvent::CaseReactivated { case_id }
            | CaseEvent::CaseClosed { case_id }
            | CaseEvent::CasePlanCompleted { case_id }
            | CaseEvent::CaseFileTransition { case_id, .. }
            | CaseEvent::PlanItemEnabled { case_id, .. }
            | CaseEvent::PlanItemStarted { case_id, .. }
            | CaseEvent::PlanItemCompleted { case_id, .. }
            | CaseEvent::PlanItemTerminated { case_id, .. }
            | CaseEvent::PlanItemSuspended { case_id, .. }
            | CaseEvent::PlanItemResumed { case_id, .. }
            | CaseEvent::PlanItemDisabled { case_id, .. }
            | CaseEvent::PlanItemReEnabled { case_id, .. }
            | CaseEvent::PlanItemFaulted { case_id, .. }
            | CaseEvent::PlanItemOccurred { case_id, .. }
            | CaseEvent::PlanItemReactivated { case_id, .. }
            | CaseEvent::PlanItemCreated { case_id, .. }
            | CaseEvent::SentrySatisfied { case_id, .. }
            | CaseEvent::SentryNotSatisfied { case_id, .. }
            | CaseEvent::DiscretionaryItemPlanned { case_id, .. } => case_id,
        }
    }
}

/// An entry of the case instance history: a timestamped, sequenced [`CaseEvent`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CaseEventRecord {
    /// Monotonically increasing sequence number, unique per case instance.
    pub sequence: u64,
    /// Point in time the event was recorded.
    pub timestamp: DateTime<Utc>,
    /// The recorded event.
    pub event: CaseEvent,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_events_roundtrip_through_json() {
        let event = CaseEvent::CaseFileTransition {
            case_id: CaseId::new("case_1"),
            item: CaseFileItemInstanceId::new("cfi_inst_1"),
            definition: CaseFileItemId::new("cfi_1"),
            transition: CaseFileItemTransition::Update,
        };
        let json = serde_json::to_string(&event).unwrap();
        let back: CaseEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back, event);
    }

    #[test]
    fn records_roundtrip_and_expose_case_id() {
        let record = CaseEventRecord {
            sequence: 7,
            timestamp: Utc::now(),
            event: CaseEvent::PlanItemOccurred {
                case_id: CaseId::new("case_1"),
                item: PlanItemInstanceId::new("pi_1"),
                definition: PlanItemDefinitionId::new("milestone_1"),
            },
        };
        let json = serde_json::to_string(&record).unwrap();
        let back: CaseEventRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, record);
        assert_eq!(back.event.case_id(), &CaseId::new("case_1"));
    }

    #[test]
    fn case_id_accessor_covers_every_variant() {
        let case_id = CaseId::new("case_1");
        let item = PlanItemInstanceId::new("pi_1");
        let definition = PlanItemDefinitionId::new("def_1");
        let events = [
            CaseEvent::CaseStarted {
                case_id: case_id.clone(),
            },
            CaseEvent::CaseSuspended {
                case_id: case_id.clone(),
            },
            CaseEvent::CaseResumed {
                case_id: case_id.clone(),
            },
            CaseEvent::CaseCompleted {
                case_id: case_id.clone(),
            },
            CaseEvent::CaseTerminated {
                case_id: case_id.clone(),
            },
            CaseEvent::CaseFailed {
                case_id: case_id.clone(),
            },
            CaseEvent::CaseReactivated {
                case_id: case_id.clone(),
            },
            CaseEvent::CaseClosed {
                case_id: case_id.clone(),
            },
            CaseEvent::CasePlanCompleted {
                case_id: case_id.clone(),
            },
            CaseEvent::CaseFileTransition {
                case_id: case_id.clone(),
                item: CaseFileItemInstanceId::new("cfi_inst_1"),
                definition: CaseFileItemId::new("cfi_1"),
                transition: CaseFileItemTransition::Create,
            },
            CaseEvent::PlanItemEnabled {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::PlanItemStarted {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::PlanItemCompleted {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::PlanItemTerminated {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::PlanItemSuspended {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::PlanItemResumed {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::PlanItemDisabled {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::PlanItemReEnabled {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::PlanItemFaulted {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::PlanItemOccurred {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::PlanItemReactivated {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::PlanItemCreated {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            },
            CaseEvent::SentrySatisfied {
                case_id: case_id.clone(),
                sentry: SentryId::new("sentry_1"),
                plan_item: definition.clone(),
            },
            CaseEvent::SentryNotSatisfied {
                case_id: case_id.clone(),
                sentry: SentryId::new("sentry_1"),
                plan_item: definition.clone(),
            },
            CaseEvent::DiscretionaryItemPlanned {
                case_id: case_id.clone(),
                item: crate::ids::DiscretionaryItemId::new("discretionary_1"),
                definition: definition.clone(),
                instance: item.clone(),
                parent: item,
            },
        ];
        assert_eq!(events.len(), 25);
        for event in events {
            assert_eq!(event.case_id(), &case_id);
        }
    }
}
