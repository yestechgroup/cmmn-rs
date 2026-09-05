//! The running case: plan item instances, case file, history, and the
//! case-level state machine.

use chrono::{DateTime, Utc};
use indexmap::IndexMap;

use crate::definition::{CaseDefinition, CaseFileItemTransition, PlanItemKind, PlanItemTransition};
use crate::event::{CaseEvent, CaseEventRecord};
use crate::ids::{
    CaseDefinitionId, CaseFileItemId, CaseId, IdAllocator, PlanItemDefinitionId,
    PlanItemInstanceId, UuidAllocator,
};
use crate::runtime::TransitionError;
use crate::runtime::case_file::CaseFile;
use crate::runtime::plan_item::PlanItemInstance;
use crate::runtime::state::{
    CaseState, CaseTransition, PlanItemEvent, PlanItemKindClass, PlanItemState,
};

/// A runtime instance of a case (CMMN 1.1 §8.4.1).
///
/// The case lifecycle is the lifecycle of the outermost stage (the case plan
/// model): [`CaseInstance::start`] puts both directly into `Active`. Case
/// state is private; mutation goes through [`CaseInstance::transition`] and
/// [`CaseInstance::dispatch_plan_item_event`]. Every successful transition
/// appends [`CaseEventRecord`]s with monotonically increasing sequences.
/// The event history is private: it is read through [`CaseInstance::history`]
/// and appended to by the guarded transition methods or
/// [`CaseInstance::record_engine_event`] — never mutated from outside.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CaseInstance {
    /// Unique identifier of this case instance.
    pub id: CaseId,
    /// The case definition this instantiates.
    pub definition_id: CaseDefinitionId,
    state: CaseState,
    /// The case file: item instances keyed by definition.
    pub case_file: CaseFile,
    /// All plan item instances, flat, keyed by instance id.
    pub plan_items: IndexMap<PlanItemInstanceId, PlanItemInstance>,
    /// The event history, in application order.
    history: Vec<CaseEventRecord>,
    /// When the case was started.
    pub created_at: DateTime<Utc>,
    /// When the case most recently reached `Completed`.
    pub completed_at: Option<DateTime<Utc>>,
    /// When the case reached `Terminated`.
    pub terminated_at: Option<DateTime<Utc>>,
    /// When the case reached `Failed`.
    pub failed_at: Option<DateTime<Utc>>,
    /// When the case was sealed in `Closed`.
    pub closed_at: Option<DateTime<Utc>>,
}

impl CaseInstance {
    /// Starts a case: instantiates the containment tree of the case plan
    /// model (the root stage and, recursively, every plan item definition
    /// referenced by a stage's children) and puts the outermost stage
    /// directly into `Active` (Table 8.6 `create`).
    ///
    /// Plan item definitions referenced only by discretionary items
    /// (planning tables, §5.4.9) are deliberately *not* instantiated at case
    /// start — they obtain instances at run time when a case worker plans
    /// the discretionary item (they are not part of any stage's children).
    /// The *entry decision* (Table 8.7: missing entry criterion = TRUE,
    /// §8.6.2: ManualActivationRule picks `enable` vs `start`) is left to the
    /// engine's quiescence loop, because rule expressions are evaluated
    /// against the case file by `cmmn-engine` — core stays
    /// evaluation-agnostic. The same applies to deeper descendants, which
    /// stay dormant until the engine activates their enclosing stage, so
    /// sentry arming remains the engine's concern.
    ///
    /// Instance ids are minted with the default [`UuidAllocator`]; for
    /// reproducible runs use [`CaseInstance::start_with_allocator`].
    pub fn start(definition: &CaseDefinition, case_id: CaseId, at: DateTime<Utc>) -> Self {
        let mut allocator = UuidAllocator;
        Self::start_with_allocator(definition, case_id, at, &mut allocator)
    }

    /// [`CaseInstance::start`] with an injected [`IdAllocator`] for every
    /// minted instance id (root, plan item children, and case file item
    /// instances).
    ///
    /// Ids never influence engine decisions (the replay invariant), so a
    /// deterministic allocator makes the whole case — including the event
    /// log that references the ids — reproducible bit for bit.
    pub fn start_with_allocator(
        definition: &CaseDefinition,
        case_id: CaseId,
        at: DateTime<Utc>,
        allocator: &mut dyn IdAllocator,
    ) -> Self {
        let mut case_file = CaseFile::new();
        for definition_id in definition.case_file_model.items.keys() {
            case_file.instantiate_with(definition_id.clone(), at, allocator);
        }

        let root_definition = &definition.plan_model.id;
        let mut plan_items: IndexMap<PlanItemInstanceId, PlanItemInstance> = IndexMap::new();
        // Depth-first walk of the containment tree. A validated definition
        // always contains the root and every referenced child; entries that
        // are somehow missing simply yield no instance.
        let mut to_visit: Vec<(PlanItemDefinitionId, Option<PlanItemInstanceId>)> =
            vec![(root_definition.clone(), None)];
        while let Some((definition_id, parent)) = to_visit.pop() {
            let Some(item) = definition.plan_model.plan_items.get(&definition_id) else {
                continue;
            };
            match parent {
                // The root case plan is created directly in `Active` (§8.4.1,
                // Table 8.6 `create`); re-visit it below to walk its children.
                None => {
                    let root_id = PlanItemInstanceId::new(allocator.new_id());
                    plan_items.insert(
                        root_id.clone(),
                        PlanItemInstance::new_active(
                            root_id.clone(),
                            definition_id.clone(),
                            kind_class(&item.kind),
                            at,
                        ),
                    );
                    to_visit.push((definition_id.clone(), Some(root_id)));
                }
                Some(parent) => {
                    if let PlanItemKind::Stage(stage) = &item.kind {
                        for child in stage.children.iter().rev() {
                            let Some(child_item) = definition.plan_model.plan_items.get(child)
                            else {
                                continue;
                            };
                            let child_id = PlanItemInstanceId::new(allocator.new_id());
                            plan_items.insert(
                                child_id.clone(),
                                PlanItemInstance::new(
                                    child_id.clone(),
                                    child.clone(),
                                    Some(parent.clone()),
                                    kind_class(&child_item.kind),
                                    at,
                                ),
                            );
                            to_visit.push((child.clone(), Some(child_id)));
                        }
                    }
                }
            }
        }

        let mut case = Self {
            id: case_id,
            definition_id: definition.id.clone(),
            state: CaseState::Active,
            case_file,
            plan_items,
            history: Vec::new(),
            created_at: at,
            completed_at: None,
            terminated_at: None,
            failed_at: None,
            closed_at: None,
        };
        case.record(
            vec![CaseEvent::CaseStarted {
                case_id: case.id.clone(),
            }],
            at,
        );
        case
    }

    /// Creates a fresh instance (`Available`) of `definition_id` under the
    /// stage instance `parent`, recording a
    /// [`CaseEvent::PlanItemCreated`].
    ///
    /// The engine uses this to instantiate a repetition successor (Table 8.8
    /// `complete`/`terminate` rows). The successor's entry/MAR decision is
    /// then applied by the engine's activation phase like any other dormant
    /// child. Requires an active case; the definition and the parent
    /// instance must exist. Instance ids are minted with the default
    /// [`UuidAllocator`]; for reproducible runs use
    /// [`CaseInstance::create_plan_item_instance_with_allocator`].
    pub fn create_plan_item_instance(
        &mut self,
        definition: &CaseDefinition,
        definition_id: &PlanItemDefinitionId,
        parent: &PlanItemInstanceId,
        at: DateTime<Utc>,
    ) -> Result<(PlanItemInstanceId, Vec<CaseEvent>), TransitionError> {
        let mut allocator = UuidAllocator;
        self.create_plan_item_instance_with_allocator(
            definition,
            definition_id,
            parent,
            at,
            &mut allocator,
        )
    }

    /// [`CaseInstance::create_plan_item_instance`] with an injected
    /// [`IdAllocator`] for the successor's instance id.
    pub fn create_plan_item_instance_with_allocator(
        &mut self,
        definition: &CaseDefinition,
        definition_id: &PlanItemDefinitionId,
        parent: &PlanItemInstanceId,
        at: DateTime<Utc>,
        allocator: &mut dyn IdAllocator,
    ) -> Result<(PlanItemInstanceId, Vec<CaseEvent>), TransitionError> {
        if self.state != CaseState::Active {
            return Err(TransitionError::CaseNotActive {
                current: format!("{:?}", self.state),
            });
        }
        let Some(item) = definition.plan_model.plan_items.get(definition_id) else {
            return Err(TransitionError::UnknownInstance {
                id: definition_id.to_string(),
            });
        };
        if !self.plan_items.contains_key(parent) {
            return Err(TransitionError::UnknownInstance {
                id: parent.to_string(),
            });
        }
        let instance = PlanItemInstance::new(
            PlanItemInstanceId::new(allocator.new_id()),
            definition_id.clone(),
            Some(parent.clone()),
            kind_class(&item.kind),
            at,
        );
        let instance_id = instance.id.clone();
        self.plan_items.insert(instance_id.clone(), instance);
        let events = vec![CaseEvent::PlanItemCreated {
            case_id: self.id.clone(),
            item: instance_id.clone(),
            definition: definition_id.clone(),
        }];
        self.record(events.clone(), at);
        Ok((instance_id, events))
    }

    /// The current case state.
    pub fn state(&self) -> CaseState {
        self.state
    }

    /// The instance id of the outermost stage (the case plan model).
    pub fn root_instance_id(&self) -> Option<PlanItemInstanceId> {
        self.plan_items
            .values()
            .find(|item| item.parent.is_none())
            .map(|item| item.id.clone())
    }

    /// The plan item instance with `id`, if present.
    pub fn plan_item(&self, id: &PlanItemInstanceId) -> Option<&PlanItemInstance> {
        self.plan_items.get(id)
    }

    /// Instance ids of the direct children of stage instance `id`.
    pub fn children_of(&self, id: &PlanItemInstanceId) -> Vec<PlanItemInstanceId> {
        self.plan_items
            .values()
            .filter(|item| item.parent.as_ref() == Some(id))
            .map(|item| item.id.clone())
            .collect()
    }

    /// Instance ids of all plan item instances currently in `state`.
    pub fn instances_in_state(&self, state: PlanItemState) -> Vec<PlanItemInstanceId> {
        self.plan_items
            .values()
            .filter(|item| item.state() == state)
            .map(|item| item.id.clone())
            .collect()
    }

    /// The recorded history.
    pub fn history(&self) -> &[CaseEventRecord] {
        &self.history
    }

    /// Records an engine-derived event — one that no guarded core
    /// transition produces, e.g. [`CaseEvent::SentrySatisfied`] or
    /// [`CaseEvent::DiscretionaryItemPlanned`] — into the history.
    ///
    /// The history is the engine's replay input, so these events MUST be
    /// recorded exactly like core events: appended at the end with the next
    /// sequence number (`history.len()`) and timestamped `at`, keeping the
    /// log contiguous and in application order (DESIGN.md "Engine design
    /// invariant"). This is the sanctioned way for the engine to append to
    /// the log; the history field itself is private.
    ///
    /// Errors with [`TransitionError::EventCaseMismatch`] when the event
    /// carries the id of a different case — a case history only ever holds
    /// its own events.
    pub fn record_engine_event(
        &mut self,
        event: CaseEvent,
        at: DateTime<Utc>,
    ) -> Result<(), TransitionError> {
        if event.case_id() != &self.id {
            return Err(TransitionError::EventCaseMismatch {
                event_case: event.case_id().to_string(),
                case: self.id.to_string(),
            });
        }
        let sequence = self.history.len() as u64;
        self.history.push(CaseEventRecord {
            sequence,
            timestamp: at,
            event,
        });
        Ok(())
    }

    /// Applies a guarded case-level transition (§8.4.1, Table 8.6).
    ///
    /// Case `suspend`/`resume`/`terminate`/`complete` drive the outermost
    /// stage and cascade down to all plan items per Table 8.9. `complete`
    /// additionally requires that no plan item is `Active`, `Enabled`, or
    /// `Suspended` (dormant `Available` items are abandoned, mirroring
    /// Table 8.9's "impossible" complete rows; RequiredRule refinement is an
    /// engine concern). `fault` never propagates (Table 8.9); the engine may
    /// instead fault the root stage first — either order ends with both case
    /// and root stage in `Failed`. `reactivate` returns the case to `Active`;
    /// a `Failed` root stage is re-activated, a `Suspended` one resumed, and a
    /// `Completed`/`Terminated` one is left for planning-driven reactivation
    /// (§8.4.1: the case may return to `Active` via planning at the outermost
    /// stage, which is M2 scope).
    pub fn transition(
        &mut self,
        event: CaseTransition,
        at: DateTime<Utc>,
    ) -> Result<Vec<CaseEvent>, TransitionError> {
        let mut events = Vec::new();
        // The dispatch_root branches below record their own history entries
        // inside `dispatch_plan_item_event`; the direct-state branches (a
        // root-less fault, reactivation of a settled root, close) only push
        // their domain event here and are recorded at the end. Recording the
        // dispatch events a second time would duplicate the log (each event
        // is observable exactly once per transition), so the dispatch
        // branches flag themselves as already recorded.
        let mut recorded = false;
        match event {
            CaseTransition::Suspend => {
                self.require_case_state(&[CaseState::Active])?;
                self.dispatch_root(PlanItemEvent::Suspend, at, &mut events)?;
                recorded = true;
            }
            CaseTransition::Resume => {
                self.require_case_state(&[CaseState::Suspended])?;
                self.dispatch_root(PlanItemEvent::Resume, at, &mut events)?;
                recorded = true;
            }
            CaseTransition::Terminate => {
                self.require_case_state(&[CaseState::Active])?;
                self.dispatch_root(PlanItemEvent::Terminate, at, &mut events)?;
                recorded = true;
            }
            CaseTransition::Complete => {
                self.require_case_state(&[CaseState::Active])?;
                let blocking = self.open_item_ids();
                if !blocking.is_empty() {
                    return Err(TransitionError::CaseNotCompletable {
                        blocking: blocking.iter().map(|id| id.to_string()).collect(),
                    });
                }
                self.dispatch_root(PlanItemEvent::Complete, at, &mut events)?;
                recorded = true;
            }
            CaseTransition::Fault => {
                self.require_case_state(&[CaseState::Active])?;
                let root_active = self
                    .root_instance_id()
                    .and_then(|root| self.plan_items.get(&root).map(|item| item.state()))
                    .is_some_and(|state| state == PlanItemState::Active);
                if root_active {
                    self.dispatch_root(PlanItemEvent::Fault, at, &mut events)?;
                    recorded = true;
                } else {
                    self.state = CaseState::Failed;
                    self.failed_at = Some(at);
                    events.push(CaseEvent::CaseFailed {
                        case_id: self.id.clone(),
                    });
                }
            }
            CaseTransition::Reactivate => {
                self.require_case_state(&[
                    CaseState::Completed,
                    CaseState::Terminated,
                    CaseState::Failed,
                    CaseState::Suspended,
                ])?;
                let root_state = self
                    .root_instance_id()
                    .and_then(|root| self.plan_items.get(&root).map(|item| item.state()));
                match root_state {
                    Some(PlanItemState::Failed) => {
                        self.dispatch_root(PlanItemEvent::Reactivate, at, &mut events)?;
                        recorded = true;
                    }
                    Some(PlanItemState::Suspended) => {
                        self.dispatch_root(PlanItemEvent::Resume, at, &mut events)?;
                        recorded = true;
                    }
                    _ => {
                        self.state = CaseState::Active;
                        events.push(CaseEvent::CaseReactivated {
                            case_id: self.id.clone(),
                        });
                    }
                }
            }
            CaseTransition::Close => {
                self.require_case_state(&[
                    CaseState::Completed,
                    CaseState::Terminated,
                    CaseState::Failed,
                    CaseState::Suspended,
                ])?;
                self.state = CaseState::Closed;
                self.closed_at = Some(at);
                events.push(CaseEvent::CaseClosed {
                    case_id: self.id.clone(),
                });
            }
        }
        if !recorded {
            self.record(events.clone(), at);
        }
        Ok(events)
    }

    /// Transitions plan item instance `target` and cascades the corresponding
    /// Table 8.9 events to its descendants.
    ///
    /// Dispatching to the root stage mirrors the case state onto the case
    /// itself (the case lifecycle *is* the outermost stage's lifecycle), so
    /// e.g. a root `complete` records [`CaseEvent::CasePlanCompleted`] and
    /// [`CaseEvent::CaseCompleted`]. Dispatching to non-root items requires
    /// the case to be `Active` (a suspended case performs no work); any
    /// dispatch is rejected once the case is `Closed`.
    ///
    /// Absorbing behavior is exactly Table 8.9: a child is skipped when its
    /// current state is not a legal source of the propagated event — this
    /// keeps `Completed`/`Terminated` children untouched under parent
    /// suspend/resume, leaves `Failed` children alone under parent suspend,
    /// and still lets a parent's termination exit `Failed`/`Disabled`
    /// children.
    pub fn dispatch_plan_item_event(
        &mut self,
        target: &PlanItemInstanceId,
        event: PlanItemEvent,
        at: DateTime<Utc>,
    ) -> Result<Vec<CaseEvent>, TransitionError> {
        let (definition_id, is_root) = {
            let Some(instance) = self.plan_items.get(target) else {
                return Err(TransitionError::UnknownInstance {
                    id: target.to_string(),
                });
            };
            (instance.definition_id.clone(), instance.parent.is_none())
        };
        if self.state == CaseState::Closed || (!is_root && self.state != CaseState::Active) {
            return Err(TransitionError::CaseNotActive {
                current: format!("{:?}", self.state),
            });
        }
        let mut events = Vec::new();
        self.transition_plan_item(target, event, &definition_id, at, &mut events)?;
        if is_root {
            self.mirror_case_state(event, at, &mut events);
        }
        self.cascade_from(target, event, at, &mut events);
        self.record(events.clone(), at);
        Ok(events)
    }

    /// Applies a case file item transition and records the resulting
    /// [`CaseEvent::CaseFileTransition`].
    ///
    /// The case file is read-only while the case is `Closed` (§8.4.1,
    /// Table 8.5); every other case state allows case file work.
    pub fn apply_case_file_transition(
        &mut self,
        definition: &CaseFileItemId,
        transition: CaseFileItemTransition,
        value: Option<serde_json::Value>,
        at: DateTime<Utc>,
    ) -> Result<Vec<CaseEvent>, TransitionError> {
        if self.state == CaseState::Closed {
            return Err(TransitionError::CaseNotActive {
                current: format!("{:?}", self.state),
            });
        }
        let item_id = self
            .case_file
            .item(definition)
            .ok_or_else(|| TransitionError::UnknownInstance {
                id: definition.to_string(),
            })?
            .id
            .clone();
        self.case_file
            .item_mut(definition)
            .ok_or_else(|| TransitionError::UnknownInstance {
                id: definition.to_string(),
            })?
            .apply_transition(transition, value, at)?;
        let events = vec![CaseEvent::CaseFileTransition {
            case_id: self.id.clone(),
            item: item_id,
            definition: definition.clone(),
            transition,
        }];
        self.record(events.clone(), at);
        Ok(events)
    }

    /// Dispatches `event` to the root stage instance.
    fn dispatch_root(
        &mut self,
        event: PlanItemEvent,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) -> Result<(), TransitionError> {
        let Some(root) = self.root_instance_id() else {
            return Err(TransitionError::UnknownInstance {
                id: "<root>".to_owned(),
            });
        };
        let produced = self.dispatch_plan_item_event(&root, event, at)?;
        events.extend(produced);
        Ok(())
    }

    /// Transitions one plan item instance, mapping observable standard events
    /// to [`CaseEvent`]s appended to `events`.
    fn transition_plan_item(
        &mut self,
        id: &PlanItemInstanceId,
        event: PlanItemEvent,
        definition_id: &PlanItemDefinitionId,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) -> Result<(), TransitionError> {
        let observables = {
            let instance = self
                .plan_items
                .get_mut(id)
                .ok_or_else(|| TransitionError::UnknownInstance { id: id.to_string() })?;
            instance.transition(event, at)?
        };
        for observable in observables {
            if let Some(domain_event) = observe(&self.id, id, definition_id, observable) {
                events.push(domain_event);
            }
        }
        Ok(())
    }

    /// Cascades Table 8.9 propagation events to the descendants of `parent`.
    ///
    /// The propagated event is selected per child from the child's own
    /// lifecycle class (Table 8.9's right-hand columns): suspension reaches
    /// Stage/Task children as `parentSuspend` and EventListener/Milestone
    /// children as `suspend`; a parent termination reaches them as `exit` /
    /// `terminate` respectively. Children whose current state is not a legal
    /// source of the propagated event are skipped (absorbing).
    fn cascade_from(
        &mut self,
        parent: &PlanItemInstanceId,
        parent_event: PlanItemEvent,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) {
        let child_ids = self.children_of(parent);
        for child_id in child_ids {
            let Some(instance) = self.plan_items.get(&child_id) else {
                continue;
            };
            let (definition_id, class) = (instance.definition_id.clone(), instance.kind_class());
            let Some(child_event) = class.cascade_event(parent_event) else {
                continue;
            };
            if self
                .transition_plan_item(&child_id, child_event, &definition_id, at, events)
                .is_ok()
            {
                self.cascade_from(&child_id, child_event, at, events);
            }
        }
    }

    /// Mirrors a root-stage transition onto the case state (§8.4.1: the case
    /// lifecycle is the lifecycle of the outermost stage).
    fn mirror_case_state(
        &mut self,
        event: PlanItemEvent,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) {
        let case_id = self.id.clone();
        let mirrored = match event {
            PlanItemEvent::Suspend => {
                self.state = CaseState::Suspended;
                Some(CaseEvent::CaseSuspended { case_id })
            }
            PlanItemEvent::Resume => {
                self.state = CaseState::Active;
                Some(CaseEvent::CaseResumed { case_id })
            }
            PlanItemEvent::Terminate | PlanItemEvent::Exit => {
                self.state = CaseState::Terminated;
                self.terminated_at = Some(at);
                Some(CaseEvent::CaseTerminated { case_id })
            }
            PlanItemEvent::Complete => {
                self.state = CaseState::Completed;
                self.completed_at = Some(at);
                events.push(CaseEvent::CasePlanCompleted {
                    case_id: case_id.clone(),
                });
                Some(CaseEvent::CaseCompleted { case_id })
            }
            PlanItemEvent::Fault => {
                self.state = CaseState::Failed;
                self.failed_at = Some(at);
                Some(CaseEvent::CaseFailed { case_id })
            }
            PlanItemEvent::Reactivate => {
                self.state = CaseState::Active;
                Some(CaseEvent::CaseReactivated { case_id })
            }
            _ => None,
        };
        if let Some(domain_event) = mirrored {
            events.push(domain_event);
        }
    }

    /// Instance ids of open (non-settled, non-dormant) plan items: `Active`,
    /// `Enabled`, or `Suspended` items block case completion.
    fn open_item_ids(&self) -> Vec<PlanItemInstanceId> {
        self.plan_items
            .values()
            .filter(|item| {
                item.parent.is_some()
                    && matches!(
                        item.state(),
                        PlanItemState::Active | PlanItemState::Enabled | PlanItemState::Suspended
                    )
            })
            .map(|item| item.id.clone())
            .collect()
    }

    fn require_case_state(&self, legal: &[CaseState]) -> Result<(), TransitionError> {
        if legal.contains(&self.state) {
            Ok(())
        } else {
            Err(TransitionError::InvalidTransition {
                state: format!("{:?}", self.state),
                event: "case transition".to_owned(),
            })
        }
    }

    fn record(&mut self, events: Vec<CaseEvent>, at: DateTime<Utc>) {
        for event in events {
            let sequence = self.history.len() as u64;
            self.history.push(CaseEventRecord {
                sequence,
                timestamp: at,
                event,
            });
        }
    }
}

/// Maps an observable standard event to its domain event.
fn observe(
    case_id: &CaseId,
    item: &PlanItemInstanceId,
    definition: &PlanItemDefinitionId,
    observable: PlanItemTransition,
) -> Option<CaseEvent> {
    let event = match observable {
        PlanItemTransition::Enable => CaseEvent::PlanItemEnabled {
            case_id: case_id.clone(),
            item: item.clone(),
            definition: definition.clone(),
        },
        PlanItemTransition::Start | PlanItemTransition::ManualStart => CaseEvent::PlanItemStarted {
            case_id: case_id.clone(),
            item: item.clone(),
            definition: definition.clone(),
        },
        PlanItemTransition::Complete => CaseEvent::PlanItemCompleted {
            case_id: case_id.clone(),
            item: item.clone(),
            definition: definition.clone(),
        },
        PlanItemTransition::Terminate | PlanItemTransition::Exit => CaseEvent::PlanItemTerminated {
            case_id: case_id.clone(),
            item: item.clone(),
            definition: definition.clone(),
        },
        PlanItemTransition::Suspend | PlanItemTransition::ParentSuspend => {
            CaseEvent::PlanItemSuspended {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            }
        }
        PlanItemTransition::Resume | PlanItemTransition::ParentResume => {
            CaseEvent::PlanItemResumed {
                case_id: case_id.clone(),
                item: item.clone(),
                definition: definition.clone(),
            }
        }
        PlanItemTransition::Disable => CaseEvent::PlanItemDisabled {
            case_id: case_id.clone(),
            item: item.clone(),
            definition: definition.clone(),
        },
        PlanItemTransition::Reenable => CaseEvent::PlanItemReEnabled {
            case_id: case_id.clone(),
            item: item.clone(),
            definition: definition.clone(),
        },
        PlanItemTransition::Fault => CaseEvent::PlanItemFaulted {
            case_id: case_id.clone(),
            item: item.clone(),
            definition: definition.clone(),
        },
        PlanItemTransition::Occur => CaseEvent::PlanItemOccurred {
            case_id: case_id.clone(),
            item: item.clone(),
            definition: definition.clone(),
        },
        PlanItemTransition::Reactivate => CaseEvent::PlanItemReactivated {
            case_id: case_id.clone(),
            item: item.clone(),
            definition: definition.clone(),
        },
        // `create` is applied by constructors and `close` by the case machine;
        // neither is ever observed from a plan item transition.
        PlanItemTransition::Create | PlanItemTransition::Close => return None,
    };
    Some(event)
}

/// The lifecycle class of a plan item definition.
fn kind_class(kind: &PlanItemKind) -> PlanItemKindClass {
    match kind {
        PlanItemKind::Task(_) | PlanItemKind::Stage(_) => PlanItemKindClass::StageTask,
        PlanItemKind::Milestone(_) | PlanItemKind::EventListener(_) => {
            PlanItemKindClass::MilestoneListener
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::definition::{
        CaseFileItemDefinition, CaseFileModel, EventListenerDefinition, MilestoneDefinition,
        Multiplicity, OnPart, PlanningMode, Sentry,
    };
    use crate::definition::{
        CasePlanModel, Criterion, PlanItemDefinition, StageDefinition, TaskDefinition, TaskType,
    };
    use crate::ids::{
        CaseDefinitionId, CaseFileItemId, CriterionId, PlanItemDefinitionId, SentryId,
    };
    use chrono::TimeZone;
    use serde_json::json;
    use std::collections::HashMap;

    const NAMES: &[&str] = &[
        "root",
        "task_a",
        "task_b",
        "stage_in",
        "task_c",
        "milestone_m",
        "listener_l",
    ];

    fn t(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 5, 11, minute, 0).unwrap()
    }

    fn task_item(id: &str, entry: &[(&str, &str)]) -> PlanItemDefinition {
        PlanItemDefinition {
            id: PlanItemDefinitionId::new(id),
            name: id.to_owned(),
            kind: PlanItemKind::Task(TaskDefinition {
                task_type: TaskType::User,
                required_role: None,
                planning_mode: PlanningMode::None,
                composition: None,
            }),
            entry_criteria: entry
                .iter()
                .map(|(criterion, sentry)| Criterion {
                    id: CriterionId::new(*criterion),
                    sentry_ref: SentryId::new(*sentry),
                })
                .collect(),
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    fn stage_item(id: &str, children: &[&str], entry: &[(&str, &str)]) -> PlanItemDefinition {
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
            entry_criteria: entry
                .iter()
                .map(|(criterion, sentry)| Criterion {
                    id: CriterionId::new(*criterion),
                    sentry_ref: SentryId::new(*sentry),
                })
                .collect(),
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    fn sentry_on(id: &str, source: &str) -> Sentry {
        Sentry {
            id: SentryId::new(id),
            on_parts: vec![OnPart::PlanItem {
                source: PlanItemDefinitionId::new(source),
                event: PlanItemTransition::Complete,
            }],
            if_part: None,
        }
    }

    /// root { task_a, task_b, stage_in { task_c }, milestone_m, listener_l }.
    /// Only `task_a` lacks entry criteria, so only it is enabled at start.
    fn definition() -> CaseDefinition {
        let doc = CaseFileItemDefinition {
            id: CaseFileItemId::new("cfi_doc"),
            name: "Document".to_owned(),
            multiplicity: Multiplicity::ZeroOrOne,
            children: Vec::new(),
            properties: Vec::new(),
        };
        let mut plan_items = IndexMap::new();
        plan_items.insert(
            PlanItemDefinitionId::new("root"),
            stage_item(
                "root",
                &["task_a", "task_b", "stage_in", "milestone_m", "listener_l"],
                &[],
            ),
        );
        plan_items.insert(
            PlanItemDefinitionId::new("task_a"),
            task_item("task_a", &[]),
        );
        plan_items.insert(
            PlanItemDefinitionId::new("task_b"),
            task_item("task_b", &[("crit_b", "sentry_b")]),
        );
        plan_items.insert(
            PlanItemDefinitionId::new("stage_in"),
            stage_item("stage_in", &["task_c"], &[("crit_s", "sentry_s")]),
        );
        plan_items.insert(
            PlanItemDefinitionId::new("task_c"),
            task_item("task_c", &[]),
        );
        plan_items.insert(
            PlanItemDefinitionId::new("milestone_m"),
            PlanItemDefinition {
                id: PlanItemDefinitionId::new("milestone_m"),
                name: "milestone_m".to_owned(),
                kind: PlanItemKind::Milestone(MilestoneDefinition {}),
                entry_criteria: vec![Criterion {
                    id: CriterionId::new("crit_m"),
                    sentry_ref: SentryId::new("sentry_m"),
                }],
                exit_criteria: Vec::new(),
                control: None,
            },
        );
        plan_items.insert(
            PlanItemDefinitionId::new("listener_l"),
            PlanItemDefinition {
                id: PlanItemDefinitionId::new("listener_l"),
                name: "listener_l".to_owned(),
                kind: PlanItemKind::EventListener(EventListenerDefinition::User),
                entry_criteria: Vec::new(),
                exit_criteria: Vec::new(),
                control: None,
            },
        );

        CaseDefinition {
            id: CaseDefinitionId::new("case_def_1"),
            name: "Fixture".to_owned(),
            case_file_model: CaseFileModel {
                items: IndexMap::from([(CaseFileItemId::new("cfi_doc"), doc)]),
                children: vec![CaseFileItemId::new("cfi_doc")],
            },
            plan_model: CasePlanModel {
                id: PlanItemDefinitionId::new("root"),
                name: "Plan".to_owned(),
                plan_items,
                sentries: IndexMap::from([
                    (SentryId::new("sentry_b"), sentry_on("sentry_b", "task_a")),
                    (SentryId::new("sentry_s"), sentry_on("sentry_s", "task_a")),
                    (SentryId::new("sentry_m"), sentry_on("sentry_m", "task_b")),
                ]),
                planning_tables: IndexMap::new(),
                discretionary_items: IndexMap::new(),
                applicability_rules: IndexMap::new(),
                auto_complete: false,
            },
            roles: IndexMap::new(),
        }
    }

    fn started_case() -> (CaseInstance, HashMap<&'static str, PlanItemInstanceId>) {
        let case = CaseInstance::start(&definition(), CaseId::new("case_1"), t(0));
        let ids = ids_of(&case);
        (case, ids)
    }

    fn ids_of(case: &CaseInstance) -> HashMap<&'static str, PlanItemInstanceId> {
        NAMES
            .iter()
            .filter_map(|name| {
                case.plan_items
                    .values()
                    .find(|item| item.definition_id.0 == *name)
                    .map(|item| (*name, item.id.clone()))
            })
            .collect()
    }

    fn state_of(
        case: &CaseInstance,
        ids: &HashMap<&'static str, PlanItemInstanceId>,
        name: &str,
    ) -> PlanItemState {
        case.plan_item(&ids[name]).unwrap().state()
    }

    #[test]
    fn start_activates_case_and_leaves_entry_decision_to_the_engine() {
        let (case, ids) = started_case();
        assert_eq!(case.state(), CaseState::Active);
        assert_eq!(state_of(&case, &ids, "root"), PlanItemState::Active);
        // Core start instantiates all items; the entry decision (missing
        // entry criterion = TRUE + ManualActivationRule, Table 8.7/§8.6.2)
        // is the engine's job since rule evaluation needs the case file.
        for name in [
            "task_a",
            "task_b",
            "stage_in",
            "task_c",
            "milestone_m",
            "listener_l",
        ] {
            assert_eq!(
                state_of(&case, &ids, name),
                PlanItemState::Available,
                "{name}"
            );
        }

        assert_eq!(case.history[0].sequence, 0);
        assert_eq!(
            case.history[0].event,
            CaseEvent::CaseStarted {
                case_id: CaseId::new("case_1")
            }
        );
        assert_eq!(case.history.len(), 1);

        let doc = case
            .case_file
            .item(&CaseFileItemId::new("cfi_doc"))
            .unwrap();
        assert_eq!(doc.state(), None);
    }

    #[test]
    fn create_plan_item_instance_makes_an_available_successor() {
        let (mut case, ids) = started_case();
        let (successor, events) = case
            .create_plan_item_instance(
                &definition(),
                &PlanItemDefinitionId::new("task_a"),
                &ids["root"],
                t(1),
            )
            .unwrap();
        assert_eq!(
            case.plan_item(&successor).unwrap().state(),
            PlanItemState::Available
        );
        assert_eq!(
            case.plan_item(&successor).unwrap().parent,
            Some(ids["root"].clone())
        );
        assert_eq!(
            events,
            vec![CaseEvent::PlanItemCreated {
                case_id: CaseId::new("case_1"),
                item: successor.clone(),
                definition: PlanItemDefinitionId::new("task_a"),
            }]
        );
        assert_eq!(
            case.history.last().unwrap().event,
            CaseEvent::PlanItemCreated {
                case_id: CaseId::new("case_1"),
                item: successor.clone(),
                definition: PlanItemDefinitionId::new("task_a"),
            }
        );

        // Unknown definition or parent is rejected.
        assert_eq!(
            case.create_plan_item_instance(
                &definition(),
                &PlanItemDefinitionId::new("ghost"),
                &ids["root"],
                t(2)
            ),
            Err(TransitionError::UnknownInstance {
                id: "ghost".to_owned()
            })
        );
        assert_eq!(
            case.create_plan_item_instance(
                &definition(),
                &PlanItemDefinitionId::new("task_a"),
                &PlanItemInstanceId::new("ghost"),
                t(2)
            ),
            Err(TransitionError::UnknownInstance {
                id: "ghost".to_owned()
            })
        );

        // Creation requires an active case.
        case.transition(CaseTransition::Suspend, t(3)).unwrap();
        assert!(matches!(
            case.create_plan_item_instance(&definition(), &PlanItemDefinitionId::new("task_a"), &ids["root"], t(4)),
            Err(TransitionError::CaseNotActive { current }) if current == "Suspended"
        ));
    }

    #[test]
    fn case_suspend_resume_cascades_and_restores_pre_suspend_states() {
        let (mut case, ids) = started_case();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(1))
            .unwrap();
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Active);

        let events = case.transition(CaseTransition::Suspend, t(2)).unwrap();
        assert_eq!(case.state(), CaseState::Suspended);
        assert!(events.contains(&CaseEvent::CaseSuspended {
            case_id: CaseId::new("case_1")
        }));
        for name in [
            "root",
            "task_a",
            "task_b",
            "stage_in",
            "task_c",
            "milestone_m",
            "listener_l",
        ] {
            assert_eq!(
                state_of(&case, &ids, name),
                PlanItemState::Suspended,
                "{name}"
            );
        }

        case.transition(CaseTransition::Resume, t(3)).unwrap();
        assert_eq!(case.state(), CaseState::Active);
        assert_eq!(state_of(&case, &ids, "root"), PlanItemState::Active);
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Active);
        assert_eq!(state_of(&case, &ids, "task_b"), PlanItemState::Available);
        assert_eq!(state_of(&case, &ids, "stage_in"), PlanItemState::Available);
        assert_eq!(state_of(&case, &ids, "task_c"), PlanItemState::Available);
        assert_eq!(
            state_of(&case, &ids, "milestone_m"),
            PlanItemState::Available
        );
        assert_eq!(
            state_of(&case, &ids, "listener_l"),
            PlanItemState::Available
        );
    }

    #[test]
    fn worker_suspended_child_returns_to_its_pre_suspend_state_on_case_resume() {
        let (mut case, ids) = started_case();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(1))
            .unwrap();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Suspend, t(2))
            .unwrap();
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Suspended);

        // Parent suspend leaves an already-suspended child alone...
        case.transition(CaseTransition::Suspend, t(3)).unwrap();
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Suspended);
        // ...and parent resume returns it to the state before ITS suspension
        // (Table 8.9 note 2).
        case.transition(CaseTransition::Resume, t(4)).unwrap();
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Active);
    }

    #[test]
    fn case_terminate_cascades_recursively_and_terminal_children_absorb() {
        let (mut case, ids) = started_case();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(1))
            .unwrap();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Complete, t(2))
            .unwrap();
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Completed);

        // Completed children absorb suspend/resume...
        case.transition(CaseTransition::Suspend, t(3)).unwrap();
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Completed);
        case.transition(CaseTransition::Resume, t(4)).unwrap();
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Completed);

        // ...and terminate (Table 8.9: Completed/Terminated are absorbing).
        case.transition(CaseTransition::Terminate, t(5)).unwrap();
        assert_eq!(case.state(), CaseState::Terminated);
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Completed);
        for name in [
            "root",
            "task_b",
            "stage_in",
            "task_c",
            "milestone_m",
            "listener_l",
        ] {
            assert_eq!(
                state_of(&case, &ids, name),
                PlanItemState::Terminated,
                "{name}"
            );
        }
        assert_eq!(case.terminated_at, Some(t(5)));
    }

    #[test]
    fn complete_is_blocked_while_items_are_open() {
        let (mut case, ids) = started_case();
        // Core-complete blocks on Active/Enabled/Suspended items; dormant
        // Available items are abandoned here — the RequiredRule refinement
        // (required-Available blocks) is the engine's concern.
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(1))
            .unwrap();
        let err = case.transition(CaseTransition::Complete, t(2)).unwrap_err();
        assert_eq!(
            err,
            TransitionError::CaseNotCompletable {
                blocking: vec![ids["task_a"].to_string()],
            }
        );
        assert_eq!(case.state(), CaseState::Active);
    }

    #[test]
    fn case_completes_when_nothing_is_open_and_reactivates() {
        let (mut case, ids) = started_case();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(1))
            .unwrap();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Complete, t(2))
            .unwrap();

        let events = case.transition(CaseTransition::Complete, t(3)).unwrap();
        assert_eq!(case.state(), CaseState::Completed);
        assert_eq!(case.completed_at, Some(t(3)));
        assert!(events.contains(&CaseEvent::CasePlanCompleted {
            case_id: CaseId::new("case_1")
        }));
        assert!(events.contains(&CaseEvent::CaseCompleted {
            case_id: CaseId::new("case_1")
        }));
        // Dormant Available items are abandoned unchanged (Table 8.9 complete
        // rows declare child transitions impossible).
        assert_eq!(state_of(&case, &ids, "task_b"), PlanItemState::Available);
        assert_eq!(state_of(&case, &ids, "root"), PlanItemState::Completed);

        case.transition(CaseTransition::Reactivate, t(4)).unwrap();
        assert_eq!(case.state(), CaseState::Active);
        // Planning-driven reactivation of the completed outermost stage is
        // M2 scope; the root stays Completed.
        assert_eq!(state_of(&case, &ids, "root"), PlanItemState::Completed);
    }

    #[test]
    fn reactivate_from_suspended_resumes_case_and_items() {
        let (mut case, ids) = started_case();
        case.transition(CaseTransition::Suspend, t(1)).unwrap();
        case.transition(CaseTransition::Reactivate, t(2)).unwrap();
        assert_eq!(case.state(), CaseState::Active);
        assert_eq!(state_of(&case, &ids, "root"), PlanItemState::Active);
        // The dormant child returns to Available: it was suspended from
        // Available (the entry decision is engine-owned) and parentResume
        // restores the pre-suspend state (Table 8.9 note 2).
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Available);
    }

    #[test]
    fn case_fault_fails_case_and_root_and_reactivates() {
        let (mut case, ids) = started_case();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(1))
            .unwrap();
        // Fault the root stage; the case mirrors it (§8.4.1 fault row).
        case.dispatch_plan_item_event(&ids["root"], PlanItemEvent::Fault, t(2))
            .unwrap();
        assert_eq!(state_of(&case, &ids, "root"), PlanItemState::Failed);
        assert_eq!(case.state(), CaseState::Failed);
        // Fault never propagates (Table 8.9).
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Active);

        case.transition(CaseTransition::Reactivate, t(3)).unwrap();
        assert_eq!(case.state(), CaseState::Active);
        assert_eq!(state_of(&case, &ids, "root"), PlanItemState::Active);
    }

    #[test]
    fn close_is_terminal_and_freezes_the_case_file() {
        let (mut case, ids) = started_case();
        case.transition(CaseTransition::Suspend, t(1)).unwrap();
        case.transition(CaseTransition::Close, t(2)).unwrap();
        assert_eq!(case.state(), CaseState::Closed);
        assert_eq!(case.closed_at, Some(t(2)));

        for event in [
            CaseTransition::Suspend,
            CaseTransition::Resume,
            CaseTransition::Terminate,
            CaseTransition::Complete,
            CaseTransition::Fault,
            CaseTransition::Reactivate,
            CaseTransition::Close,
        ] {
            assert!(case.transition(event, t(3)).is_err());
        }
        let err = case
            .apply_case_file_transition(
                &CaseFileItemId::new("cfi_doc"),
                CaseFileItemTransition::Create,
                Some(json!("x")),
                t(3),
            )
            .unwrap_err();
        assert!(matches!(err, TransitionError::CaseNotActive { current } if current == "Closed"));
        let _ = ids;
    }

    #[test]
    fn case_transitions_rejected_from_wrong_states() {
        let (mut case, _ids) = started_case();
        for event in [
            CaseTransition::Close,
            CaseTransition::Reactivate,
            CaseTransition::Resume,
        ] {
            assert!(case.transition(event, t(1)).is_err(), "{event:?}");
        }
        case.transition(CaseTransition::Terminate, t(2)).unwrap();
        for event in [
            CaseTransition::Suspend,
            CaseTransition::Resume,
            CaseTransition::Terminate,
            CaseTransition::Complete,
            CaseTransition::Fault,
        ] {
            assert!(case.transition(event, t(3)).is_err(), "{event:?}");
        }
    }

    #[test]
    fn dispatching_to_items_of_a_suspended_case_is_rejected() {
        let (mut case, ids) = started_case();
        case.transition(CaseTransition::Suspend, t(1)).unwrap();
        let err = case
            .dispatch_plan_item_event(&ids["task_b"], PlanItemEvent::Enable, t(2))
            .unwrap_err();
        assert!(
            matches!(err, TransitionError::CaseNotActive { current } if current == "Suspended")
        );
    }

    #[test]
    fn dispatching_to_unknown_instance_is_rejected() {
        let (mut case, _ids) = started_case();
        let err = case
            .dispatch_plan_item_event(
                &PlanItemInstanceId::new("ghost"),
                PlanItemEvent::Start,
                t(1),
            )
            .unwrap_err();
        assert_eq!(
            err,
            TransitionError::UnknownInstance {
                id: "ghost".to_owned()
            }
        );
    }

    #[test]
    fn exit_terminates_an_active_item_directly() {
        let (mut case, ids) = started_case();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(1))
            .unwrap();
        let events = case
            .dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Exit, t(2))
            .unwrap();
        assert_eq!(state_of(&case, &ids, "task_a"), PlanItemState::Terminated);
        assert!(events.contains(&CaseEvent::PlanItemTerminated {
            case_id: CaseId::new("case_1"),
            item: ids["task_a"].clone(),
            definition: PlanItemDefinitionId::new("task_a"),
        }));
        // Non-root exit does not disturb the case.
        assert_eq!(case.state(), CaseState::Active);
    }

    #[test]
    fn case_file_transitions_record_events_and_mutate_content() {
        let (mut case, _ids) = started_case();
        let doc = CaseFileItemId::new("cfi_doc");
        let events = case
            .apply_case_file_transition(
                &doc,
                CaseFileItemTransition::Create,
                Some(json!({"v": 1})),
                t(1),
            )
            .unwrap();
        assert_eq!(events.len(), 1);
        let CaseEvent::CaseFileTransition {
            item,
            definition,
            transition,
            ..
        } = &events[0]
        else {
            panic!("expected CaseFileTransition");
        };
        assert_eq!(*definition, doc);
        assert_eq!(*transition, CaseFileItemTransition::Create);
        let instance = case.case_file.item(&doc).unwrap();
        assert_eq!(&instance.id, item);
        assert_eq!(
            instance.state(),
            Some(crate::runtime::CaseFileItemState::Available)
        );

        case.apply_case_file_transition(
            &doc,
            CaseFileItemTransition::Update,
            Some(json!({"v": 2})),
            t(2),
        )
        .unwrap();
        assert_eq!(
            case.case_file.item(&doc).unwrap().value,
            Some(json!({"v": 2}))
        );
    }

    #[test]
    fn history_sequences_are_strictly_monotonic() {
        let (mut case, ids) = started_case();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(1))
            .unwrap();
        case.transition(CaseTransition::Suspend, t(2)).unwrap();
        case.transition(CaseTransition::Resume, t(3)).unwrap();
        case.apply_case_file_transition(
            &CaseFileItemId::new("cfi_doc"),
            CaseFileItemTransition::Create,
            Some(json!("content")),
            t(4),
        )
        .unwrap();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Complete, t(5))
            .unwrap();

        for (index, record) in case.history.iter().enumerate() {
            assert_eq!(record.sequence, index as u64);
        }
        for pair in case.history.windows(2) {
            assert!(pair[0].timestamp <= pair[1].timestamp);
        }
        assert!(case.history.len() > 5);
    }

    #[test]
    fn case_instance_roundtrips_through_json() {
        let (mut case, ids) = started_case();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(1))
            .unwrap();
        case.apply_case_file_transition(
            &CaseFileItemId::new("cfi_doc"),
            CaseFileItemTransition::Create,
            Some(json!({"v": 1})),
            t(2),
        )
        .unwrap();
        case.transition(CaseTransition::Suspend, t(3)).unwrap();

        let json = serde_json::to_string(&case).unwrap();
        let back: CaseInstance = serde_json::from_str(&json).unwrap();
        assert_eq!(back, case);
    }

    #[test]
    fn full_case_snapshot_state_fields_keep_the_old_serde_shape() {
        // The plan item `state`/`pre_suspend` fields inside a full case
        // snapshot render byte-identically to the pre-restingstate format:
        // field names and order are unchanged and the machine `StateValue`
        // serializes exactly like the old derived enum. Each assertion checks
        // a contiguous slice of the compact JSON of a driven case.
        let (mut case, ids) = started_case();

        let json = serde_json::to_string(&case).unwrap();
        assert!(
            json.contains(r#""state":"Active","kind_class":"StageTask","pre_suspend":null"#),
            "root starts Active: {json}"
        );
        assert!(
            json.contains(r#""state":"Available","kind_class":"StageTask","pre_suspend":null"#),
            "dormant children start Available: {json}"
        );

        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(1))
            .unwrap();
        case.transition(CaseTransition::Suspend, t(2)).unwrap();
        let json = serde_json::to_string(&case).unwrap();
        assert!(
            json.contains(r#""state":"Suspended","kind_class":"StageTask","pre_suspend":"Active""#),
            "task_a suspended from Active records its pre-suspend state: {json}"
        );
        assert!(
            json.contains(
                r#""state":"Suspended","kind_class":"StageTask","pre_suspend":"Available""#
            ),
            "task_b suspended from Available records its pre-suspend state: {json}"
        );
        assert!(
            json.contains(
                r#""state":"Suspended","kind_class":"MilestoneListener","pre_suspend":"Available""#
            ),
            "the milestone suspends through its own table (plain suspend): {json}"
        );

        case.transition(CaseTransition::Resume, t(3)).unwrap();
        let json = serde_json::to_string(&case).unwrap();
        assert!(
            json.contains(r#""state":"Active","kind_class":"StageTask","pre_suspend":null"#),
            "resume clears the suspension memory: {json}"
        );
        assert!(
            json.contains(r#""state":"Available","kind_class":"StageTask","pre_suspend":null"#),
            "previously-Available children return to Available: {json}"
        );
    }

    #[test]
    fn every_case_level_transition_records_each_event_exactly_once() {
        // The history is the event log: a transition must append exactly
        // the events it returns, in order, without duplicates. Case-level
        // transitions dispatch through `dispatch_plan_item_event`, which
        // already records; a second record pass at the top level used to
        // duplicate the whole batch (regression: the persistence layer
        // notifies consumers with the history slice of an apply).
        let (mut case, ids) = started_case();
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(1))
            .unwrap();

        for (label, event) in [
            ("suspend", CaseTransition::Suspend),
            ("resume", CaseTransition::Resume),
            ("terminate", CaseTransition::Terminate),
        ] {
            let pre = case.history.len();
            let events = case.transition(event, t(2)).unwrap();
            assert!(!events.is_empty(), "{label} produced no events");
            let appended = &case.history[pre..];
            assert_eq!(appended.len(), events.len(), "{label} duplicated the log");
            for (record, returned) in appended.iter().zip(&events) {
                assert_eq!(record.event, *returned, "{label} reordered the log");
            }
        }

        // The direct-state branch (close of a suspended case) records once too.
        let (mut case, _ids) = started_case();
        case.transition(CaseTransition::Suspend, t(1)).unwrap();
        let pre = case.history.len();
        let events = case.transition(CaseTransition::Close, t(2)).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(case.history.len() - pre, 1);
        for (index, record) in case.history.iter().enumerate() {
            assert_eq!(record.sequence, index as u64);
        }
    }

    // ------------------------------------------------------------------
    // Determinism: injected ID allocation (Task: IdAllocator)
    // ------------------------------------------------------------------

    #[test]
    fn start_with_sequential_allocators_produces_byte_identical_cases() {
        // Two starts fed with fresh sequential allocators mint identical
        // instance ids (plan item instances *and* case file item instances),
        // so the whole case — including the event log that references the
        // ids — is byte-identical.
        let mut first_allocator = crate::ids::SequentialAllocator::default();
        let mut second_allocator = crate::ids::SequentialAllocator::default();
        let first = CaseInstance::start_with_allocator(
            &definition(),
            CaseId::new("case_1"),
            t(0),
            &mut first_allocator,
        );
        let second = CaseInstance::start_with_allocator(
            &definition(),
            CaseId::new("case_1"),
            t(0),
            &mut second_allocator,
        );
        assert_eq!(first, second);
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&second).unwrap()
        );
        assert_eq!(first_allocator.issued(), second_allocator.issued());
        // The default (UUID) start remains available and non-deterministic.
        let random = CaseInstance::start(&definition(), CaseId::new("case_1"), t(0));
        assert_ne!(
            serde_json::to_string(&random).unwrap(),
            serde_json::to_string(&first).unwrap()
        );
    }

    #[test]
    fn successor_creation_with_a_sequential_allocator_is_deterministic() {
        let drive = |allocator: &mut dyn crate::ids::IdAllocator| {
            let mut case = CaseInstance::start_with_allocator(
                &definition(),
                CaseId::new("case_1"),
                t(0),
                allocator,
            );
            let ids = ids_of(&case);
            let (successor, _) = case
                .create_plan_item_instance_with_allocator(
                    &definition(),
                    &PlanItemDefinitionId::new("task_a"),
                    &ids["root"],
                    t(1),
                    allocator,
                )
                .unwrap();
            (case, successor)
        };
        let mut allocator_a = crate::ids::SequentialAllocator::default();
        let mut allocator_b = crate::ids::SequentialAllocator::default();
        let (case_a, successor_a) = drive(&mut allocator_a);
        let (case_b, successor_b) = drive(&mut allocator_b);
        assert_eq!(successor_a, successor_b);
        assert_eq!(case_a, case_b);
        assert_eq!(
            serde_json::to_string(&case_a).unwrap(),
            serde_json::to_string(&case_b).unwrap()
        );
        // Ids minted after the load-shaped start continue deterministically:
        // a fresh allocator would collide with ids already issued, so callers
        // keep one allocator across the whole run (documented on IdAllocator).
        assert_eq!(allocator_a.issued(), allocator_b.issued());
    }

    #[test]
    fn record_engine_event_appends_with_the_next_sequence_and_validates_the_case_id() {
        let (mut case, ids) = started_case();
        let pre = case.history.len() as u64;
        let event = CaseEvent::SentrySatisfied {
            case_id: case.id.clone(),
            sentry: SentryId::new("sentry_b"),
            plan_item: PlanItemDefinitionId::new("task_b"),
        };
        case.record_engine_event(event.clone(), t(1)).unwrap();
        assert_eq!(case.history.len() as u64, pre + 1);
        let record = case.history.last().unwrap();
        assert_eq!(record.sequence, pre);
        assert_eq!(record.timestamp, t(1));
        assert_eq!(record.event, event);

        // Engine events keep the interleaving with core events contiguous.
        case.dispatch_plan_item_event(&ids["task_a"], PlanItemEvent::Start, t(2))
            .unwrap();
        for (index, record) in case.history.iter().enumerate() {
            assert_eq!(record.sequence, index as u64);
        }

        // An event of another case is rejected and leaves the log untouched.
        let foreign = CaseEvent::CaseStarted {
            case_id: CaseId::new("other"),
        };
        let pre = case.history.len();
        let error = case.record_engine_event(foreign, t(3)).unwrap_err();
        assert_eq!(
            error,
            TransitionError::EventCaseMismatch {
                event_case: "other".to_owned(),
                case: "case_1".to_owned(),
            }
        );
        assert_eq!(case.history.len(), pre);
    }
}
