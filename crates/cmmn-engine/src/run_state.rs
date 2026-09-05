//! Replay-derived sentry bookkeeping for the quiescence loop.
//!
//! The engine keeps no run-state map of its own: at the start of every
//! `apply` the sentry accumulation and one-shot consumption state is rebuilt
//! deterministically from [`cmmn_core::runtime::CaseInstance::history`], and
//! events emitted during the current apply are folded in incrementally.

use std::collections::HashSet;

use cmmn_core::definition::{CaseFileItemTransition, CasePlanModel, PlanItemTransition};
use cmmn_core::event::{CaseEvent, CaseEventRecord};
use cmmn_core::ids::{CaseFileItemId, PlanItemDefinitionId, SentryId};
use indexmap::IndexMap;

/// The source an on-part watches, as a lookup key for the reverse index.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum OnPartKey {
    /// A plan item definition's observable standard event (Table 5.31).
    PlanItem(PlanItemDefinitionId, PlanItemTransition),
    /// A case file item definition's transition (Table 5.29).
    CaseFileItem(CaseFileItemId, CaseFileItemTransition),
}

/// Reverse index: watched source → the sentry on-parts (id + position) watching it.
pub(crate) type OnPartIndex = std::collections::HashMap<OnPartKey, Vec<(SentryId, usize)>>;

/// Per-case sentry satisfaction state derived from the event history.
#[derive(Debug, Clone)]
pub(crate) struct RunState {
    accumulated: IndexMap<SentryId, Vec<bool>>,
    consumed: HashSet<(PlanItemDefinitionId, SentryId)>,
    case_file_seen: bool,
}

impl RunState {
    /// An empty state with one accumulation slot per sentry on-part.
    pub(crate) fn new(plan_model: &CasePlanModel) -> Self {
        let mut accumulated = IndexMap::new();
        for sentry in plan_model.sentries.values() {
            accumulated.insert(sentry.id.clone(), vec![false; sentry.on_parts.len()]);
        }
        Self {
            accumulated,
            consumed: HashSet::new(),
            case_file_seen: false,
        }
    }

    /// Rebuilds the state by replaying the case history in order.
    pub(crate) fn replay(
        plan_model: &CasePlanModel,
        history: &[CaseEventRecord],
        index: &OnPartIndex,
    ) -> Self {
        let mut state = Self::new(plan_model);
        for record in history {
            state.observe(&record.event, index);
        }
        state
    }

    /// Folds one event into the accumulation/consumption state.
    pub(crate) fn observe(&mut self, event: &CaseEvent, index: &OnPartIndex) {
        match event {
            CaseEvent::CaseFileTransition {
                definition,
                transition,
                ..
            } => {
                self.case_file_seen = true;
                let key = OnPartKey::CaseFileItem(definition.clone(), *transition);
                if let Some(hits) = index.get(&key) {
                    for (sentry_id, position) in hits {
                        self.mark(sentry_id, *position);
                    }
                }
            }
            CaseEvent::SentrySatisfied {
                sentry, plan_item, ..
            } => {
                self.consumed.insert((plan_item.clone(), sentry.clone()));
            }
            other => {
                if let Some((definition, transitions)) = observed_transitions(other) {
                    for transition in transitions {
                        let key = OnPartKey::PlanItem(definition.clone(), transition);
                        if let Some(hits) = index.get(&key) {
                            for (sentry_id, position) in hits {
                                self.mark(sentry_id, *position);
                            }
                        }
                    }
                }
            }
        }
    }

    /// Folds a batch of events into the state.
    pub(crate) fn observe_all(&mut self, events: &[CaseEvent], index: &OnPartIndex) {
        for event in events {
            self.observe(event, index);
        }
    }

    /// Whether every on-part of the sentry has occurred (vacuously true for
    /// on-part-less sentries).
    pub(crate) fn is_satisfied(&self, sentry_id: &SentryId) -> bool {
        self.accumulated
            .get(sentry_id)
            .is_some_and(|parts| parts.iter().all(|&part| part))
    }

    /// Whether a case file transition has ever been observed; on-part-less
    /// sentries evaluate their if-part only afterwards (§8.5).
    pub(crate) fn case_file_seen(&self) -> bool {
        self.case_file_seen
    }

    /// Whether the criterion (owner, sentry) already fired (one-shot).
    pub(crate) fn is_consumed(&self, owner: &PlanItemDefinitionId, sentry_id: &SentryId) -> bool {
        self.consumed.contains(&(owner.clone(), sentry_id.clone()))
    }

    /// Marks the criterion (owner, sentry) as fired.
    pub(crate) fn consume(&mut self, owner: &PlanItemDefinitionId, sentry_id: &SentryId) {
        self.consumed.insert((owner.clone(), sentry_id.clone()));
    }

    fn mark(&mut self, sentry_id: &SentryId, position: usize) {
        if let Some(parts) = self.accumulated.get_mut(sentry_id)
            && let Some(part) = parts.get_mut(position)
        {
            *part = true;
        }
    }
}

/// The plan item standard events (Table 5.31) a domain event corresponds to.
///
/// `PlanItemStarted/Terminated/Suspended/Resumed` do not distinguish the
/// spec's paired standard events (`start`/`manualStart`, `terminate`/`exit`,
/// `suspend`/`parentSuspend`, `resume`/`parentResume`), so both are matched.
fn observed_transitions(
    event: &CaseEvent,
) -> Option<(&PlanItemDefinitionId, Vec<PlanItemTransition>)> {
    let (definition, mut transitions) = match event {
        CaseEvent::PlanItemEnabled { definition, .. } => {
            (definition, vec![PlanItemTransition::Enable])
        }
        CaseEvent::PlanItemCreated { definition, .. } => {
            (definition, vec![PlanItemTransition::Create])
        }
        CaseEvent::PlanItemStarted { definition, .. } => (
            definition,
            vec![PlanItemTransition::Start, PlanItemTransition::ManualStart],
        ),
        CaseEvent::PlanItemCompleted { definition, .. } => {
            (definition, vec![PlanItemTransition::Complete])
        }
        CaseEvent::PlanItemOccurred { definition, .. } => {
            (definition, vec![PlanItemTransition::Occur])
        }
        CaseEvent::PlanItemTerminated { definition, .. } => (
            definition,
            vec![PlanItemTransition::Terminate, PlanItemTransition::Exit],
        ),
        CaseEvent::PlanItemSuspended { definition, .. } => (
            definition,
            vec![
                PlanItemTransition::Suspend,
                PlanItemTransition::ParentSuspend,
            ],
        ),
        CaseEvent::PlanItemResumed { definition, .. } => (
            definition,
            vec![PlanItemTransition::Resume, PlanItemTransition::ParentResume],
        ),
        CaseEvent::PlanItemDisabled { definition, .. } => {
            (definition, vec![PlanItemTransition::Disable])
        }
        CaseEvent::PlanItemReEnabled { definition, .. } => {
            (definition, vec![PlanItemTransition::Reenable])
        }
        CaseEvent::PlanItemFaulted { definition, .. } => {
            (definition, vec![PlanItemTransition::Fault])
        }
        CaseEvent::PlanItemReactivated { definition, .. } => {
            (definition, vec![PlanItemTransition::Reactivate])
        }
        _ => return None,
    };
    transitions.dedup();
    Some((definition, transitions))
}
