//! The event-driven case engine: action translation, sentry evaluation, and
//! the quiescence loop.
//!
//! [`CaseEngine`] owns a validated [`CaseDefinition`] with eagerly parsed
//! if-parts and precomputed reverse indexes. [`CaseEngine::apply`] translates
//! a [`CaseAction`] into guarded [`CaseInstance`] transitions, then loops
//! until quiescent: sentry evaluation (cascading), activation of
//! unconditional children of newly started stages, nested-stage
//! auto-completion, and case auto-completion. All emitted
//! [`CaseEvent`]s are returned in order; the instance's history remains the
//! sole source of truth (sentry state is replayed from it per apply).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use cmmn_core::definition::{
    CaseDefinition, CaseFileItemTransition, EventListenerDefinition, MappingDirection, OnPart,
    ParameterMapping, PlanItemKind, PlanningTableContext, Rule, TaskComposition,
    TaskCompositionKind, TaskDefinition,
};
use cmmn_core::duration::parse_iso8601_duration;
use cmmn_core::event::CaseEvent;
use cmmn_core::expression::{Expression, feel_scope_from_json};
use cmmn_core::ids::{
    ApplicabilityRuleId, CaseId, DiscretionaryItemId, IdAllocator, PlanItemDefinitionId,
    PlanItemInstanceId, PlanningTableId, RoleId, SentryId, UuidAllocator,
};
use cmmn_core::runtime::{
    CaseFileItemState, CaseInstance, CaseState, CaseTransition, PlanItemEvent, PlanItemKindClass,
    PlanItemState, TransitionError,
};
use indexmap::IndexMap;
use restingstate_core::guards::GuardRegistry;

use crate::action::CaseAction;
use crate::error::{EngineError, PlanningError, TaskMappingError, TimerError};
use crate::executor::{ParameterValue, TaskExecutor, TaskRequest};
use crate::run_state::{OnPartIndex, OnPartKey, RunState};
use crate::scope::{case_file_scope_json, evaluate_expression};
use crate::sentry::{build_if_part_registry, if_part_guard_name, map_guard_error};

/// Safety cap for the quiescence loop.
const QUIESCENCE_LIMIT: usize = 10_000;

/// A criterion (entry or exit) on a plan item definition, referencing a sentry.
#[derive(Debug, Clone)]
struct SentryCriterion {
    owner: PlanItemDefinitionId,
    is_exit: bool,
}

/// The stage-specific parts of a plan item definition.
#[derive(Debug, Clone)]
struct StageInfo {
    children: Vec<PlanItemDefinitionId>,
    auto_complete: bool,
}

/// The event-driven CMMN 1.1 case engine (DESIGN.md architecture layer).
#[derive(Debug, Clone)]
pub struct CaseEngine {
    model: CaseDefinition,
    if_parts: IndexMap<SentryId, Expression>,
    on_part_index: OnPartIndex,
    criteria_index: IndexMap<SentryId, Vec<SentryCriterion>>,
    stages: IndexMap<PlanItemDefinitionId, StageInfo>,
    kind_classes: HashMap<PlanItemDefinitionId, PlanItemKindClass>,
    /// Applicability rule conditions, eagerly parsed (Table 5.38).
    applicability: IndexMap<ApplicabilityRuleId, Expression>,
    /// Planning table per context plan item definition (Stage or User task).
    table_by_context: HashMap<PlanItemDefinitionId, PlanningTableId>,
    /// Timer event listener durations, eagerly parsed at construction
    /// (Table 5.19 `timerExpression`; invalid ISO-8601 fails construction
    /// like bad FEEL does).
    timer_durations: HashMap<PlanItemDefinitionId, Duration>,
    /// The registered [`TaskExecutor`]s (M2d), one per composition kind.
    /// Executors are a service seam, not engine state: they are invoked
    /// inside `apply`, and their *outcomes* are recorded as history events,
    /// keeping the engine stateless w.r.t. instances (DESIGN.md).
    task_executors: HashMap<TaskCompositionKind, Arc<dyn TaskExecutor>>,
    /// Whether a FALSE sentry if-part evaluation is recorded as
    /// [`CaseEvent::SentryNotSatisfied`] (opt-in audit; default off).
    record_unsatisfied_sentries: bool,
}

/// One discretionary item offered for planning right now.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanningOption {
    /// The discretionary item offered.
    pub item: DiscretionaryItemId,
    /// Its human-readable name.
    pub name: String,
    /// The task definition that would be instantiated.
    pub definition: PlanItemDefinitionId,
    /// The planning table offering it.
    pub table: PlanningTableId,
    /// The context instance to plan into (a `Stage` instance, or a `User`
    /// task instance whose parent stage receives the planned instance).
    pub context: PlanItemInstanceId,
    /// Roles authorized to plan this item (empty = any role).
    pub authorized_roles: Vec<RoleId>,
}

impl CaseEngine {
    /// Validates the model, eagerly parses every sentry if-part and plan
    /// item rule condition (invalid FEEL is a construction error), and
    /// builds the on-part and criterion reverse indexes.
    pub fn new(model: CaseDefinition) -> Result<Self, EngineError> {
        model.validate()?;
        let mut if_parts = IndexMap::new();
        for sentry in model.plan_model.sentries.values() {
            if let Some(if_part) = &sentry.if_part {
                let parsed = Expression::parse(if_part.language.clone(), if_part.source.clone())?;
                if_parts.insert(sentry.id.clone(), parsed);
            }
        }
        for item in model.plan_model.plan_items.values() {
            let Some(control) = &item.control else {
                continue;
            };
            for rule in [
                &control.manual_activation_rule,
                &control.required_rule,
                &control.repetition_rule,
            ] {
                if let Some(rule) = rule
                    && let Some(condition) = &rule.condition
                {
                    Expression::parse(condition.language.clone(), condition.source.clone())?;
                }
            }
        }
        for item in model.plan_model.plan_items.values() {
            if let PlanItemKind::Task(task) = &item.kind
                && let Some(composition) = &task.composition
            {
                for mapping in composition.mappings() {
                    if let Some(transformation) = &mapping.transformation {
                        // Parameter mapping transformations parse eagerly
                        // like sentry if-parts; invalid FEEL fails engine
                        // construction (evaluation re-parses against the
                        // runtime scope).
                        Expression::parse(
                            transformation.language.clone(),
                            transformation.source.clone(),
                        )?;
                    }
                }
            }
        }
        let mut applicability = IndexMap::new();
        for rule in model.plan_model.applicability_rules.values() {
            if let Some(condition) = &rule.condition {
                let parsed =
                    Expression::parse(condition.language.clone(), condition.source.clone())?;
                applicability.insert(rule.id.clone(), parsed);
            }
        }
        let mut table_by_context: HashMap<PlanItemDefinitionId, PlanningTableId> = HashMap::new();
        for table in model.plan_model.planning_tables.values() {
            let context_id = match &table.context {
                PlanningTableContext::Stage(id) | PlanningTableContext::HumanTask(id) => id,
            };
            table_by_context
                .entry(context_id.clone())
                .or_insert_with(|| table.id.clone());
        }
        let mut timer_durations = HashMap::new();
        for (item_id, item) in &model.plan_model.plan_items {
            let Some(source) = timer_duration_iso(&item.kind) else {
                continue;
            };
            let parsed =
                parse_iso8601_duration(source).map_err(|error| EngineError::TimerDuration {
                    plan_item_id: item_id.to_string(),
                    error,
                })?;
            timer_durations.insert(item_id.clone(), parsed);
        }
        let mut on_part_index: OnPartIndex = HashMap::new();
        for sentry in model.plan_model.sentries.values() {
            for (position, on_part) in sentry.on_parts.iter().enumerate() {
                let key = match on_part {
                    OnPart::PlanItem { source, event } => {
                        OnPartKey::PlanItem(source.clone(), *event)
                    }
                    OnPart::CaseFileItem { source, transition } => {
                        OnPartKey::CaseFileItem(source.clone(), *transition)
                    }
                };
                on_part_index
                    .entry(key)
                    .or_default()
                    .push((sentry.id.clone(), position));
            }
        }
        let mut criteria_index: IndexMap<SentryId, Vec<SentryCriterion>> = IndexMap::new();
        let mut kind_classes = HashMap::new();
        let mut stages = IndexMap::new();
        for (item_id, item) in &model.plan_model.plan_items {
            kind_classes.insert(item_id.clone(), kind_class(&item.kind));
            if let PlanItemKind::Stage(stage) = &item.kind {
                stages.insert(
                    item_id.clone(),
                    StageInfo {
                        children: stage.children.clone(),
                        auto_complete: stage.auto_complete,
                    },
                );
            }
            for criterion in &item.entry_criteria {
                criteria_index
                    .entry(criterion.sentry_ref.clone())
                    .or_default()
                    .push(SentryCriterion {
                        owner: item_id.clone(),
                        is_exit: false,
                    });
            }
            for criterion in &item.exit_criteria {
                criteria_index
                    .entry(criterion.sentry_ref.clone())
                    .or_default()
                    .push(SentryCriterion {
                        owner: item_id.clone(),
                        is_exit: true,
                    });
            }
        }
        Ok(Self {
            model,
            if_parts,
            on_part_index,
            criteria_index,
            stages,
            kind_classes,
            applicability,
            table_by_context,
            timer_durations,
            task_executors: HashMap::new(),
            record_unsatisfied_sentries: false,
        })
    }

    /// Registers `executor` as the executor of composition kind `kind`
    /// (M2d, builder style).
    ///
    /// A later registration for the same kind replaces the earlier one.
    /// Executors are invoked inside [`CaseEngine::apply`] (and `start`) when
    /// a Process/Case/Decision task instance of that kind becomes `Active`.
    /// A task instance that becomes `Active` without a registered executor
    /// makes the apply fail with [`EngineError::UnsupportedTask`].
    pub fn with_task_executor(
        mut self,
        kind: TaskCompositionKind,
        executor: Arc<dyn TaskExecutor>,
    ) -> Self {
        self.task_executors.insert(kind, executor);
        self
    }

    /// Enables (or disables) recording of unsatisfied sentry evaluations
    /// (builder style; default off).
    ///
    /// When enabled, every armed, fully accumulated, unconsumed criterion
    /// whose sentry if-part evaluates FALSE is recorded as
    /// [`CaseEvent::SentryNotSatisfied`] — in the returned events and in the
    /// case history — **at most once per criterion per apply** (a FALSE
    /// criterion is re-evaluated on every quiescence pass). The record is an
    /// audit trail only: it changes no sentry state, so replay is unaffected.
    /// Condition-less sentries never evaluate FALSE and so are never
    /// recorded.
    pub fn with_unsatisfied_sentry_recording(mut self, enabled: bool) -> Self {
        self.record_unsatisfied_sentries = enabled;
        self
    }

    /// The case definition this engine drives.
    pub fn model(&self) -> &CaseDefinition {
        &self.model
    }

    /// The plan item instance instantiating `definition_id`, if any.
    pub fn find_instance(
        case: &CaseInstance,
        definition_id: &PlanItemDefinitionId,
    ) -> Option<PlanItemInstanceId> {
        case.plan_items
            .values()
            .find(|item| &item.definition_id == definition_id)
            .map(|item| item.id.clone())
    }

    /// The instance of `definition_id` whose criterion-arming state matches:
    /// an `Available` instance for entry criteria, an `Active` one for exit
    /// criteria (§8.5). With repetition there can be several instances of
    /// one definition; the first matching instance in insertion order wins.
    fn find_armed_instance(
        case: &CaseInstance,
        definition_id: &PlanItemDefinitionId,
        is_exit: bool,
    ) -> Option<PlanItemInstanceId> {
        let wanted = if is_exit {
            PlanItemState::Active
        } else {
            PlanItemState::Available
        };
        case.plan_items
            .values()
            .find(|item| &item.definition_id == definition_id && item.state() == wanted)
            .map(|item| item.id.clone())
    }

    /// Starts a case: instantiates the plan model via the core, replays the
    /// start events, and runs the quiescence loop. Instance ids are minted
    /// with the default [`UuidAllocator`].
    pub fn start(
        &self,
        case_id: CaseId,
        at: DateTime<Utc>,
    ) -> Result<(CaseInstance, Vec<CaseEvent>), EngineError> {
        let mut allocator = UuidAllocator;
        self.start_with_allocator(case_id, at, &mut allocator)
    }

    /// [`CaseEngine::start`] with an injected [`IdAllocator`] for every
    /// instance id minted during the start (containment tree, case file
    /// instances) and the quiescence loop that follows.
    ///
    /// Engine decisions never depend on the concrete ids (the replay
    /// invariant), so two starts driven with fresh sequential allocators
    /// produce identical cases and event logs — pinned by the replay
    /// determinism tests.
    pub fn start_with_allocator(
        &self,
        case_id: CaseId,
        at: DateTime<Utc>,
        allocator: &mut dyn IdAllocator,
    ) -> Result<(CaseInstance, Vec<CaseEvent>), EngineError> {
        let mut case = CaseInstance::start_with_allocator(&self.model, case_id, at, allocator);
        let mut events: Vec<CaseEvent> = case
            .history()
            .iter()
            .map(|record| record.event.clone())
            .collect();
        let mut terminal = Vec::new();
        self.run_to_quiescence(&mut case, at, &mut events, &mut terminal, allocator)?;
        Ok((case, events))
    }

    /// Applies `action` to `case` and returns every emitted
    /// [`CaseEvent`] (action events first, then consequential events in
    /// emission order). Instance ids are minted with the default
    /// [`UuidAllocator`].
    pub fn apply(
        &self,
        case: &mut CaseInstance,
        action: CaseAction,
        at: DateTime<Utc>,
    ) -> Result<Vec<CaseEvent>, EngineError> {
        let mut allocator = UuidAllocator;
        self.apply_with_allocator(case, action, at, &mut allocator)
    }

    /// [`CaseEngine::apply`] with an injected [`IdAllocator`] for every
    /// instance id the apply mints (repetition successors, planned
    /// occurrences). Use a fresh sequential allocator per deterministic run.
    ///
    /// Plan item work and the suspend/terminate/complete case transitions
    /// require an active case ([`EngineError::CaseNotActive`]); case file
    /// work is allowed in any non-closed case state and `resume` in any
    /// state the core transition table accepts. `CompleteCase` additionally
    /// rejects completion while required items are unsettled
    /// ([`TransitionError::CaseNotCompletable`], §8.6.3).
    pub fn apply_with_allocator(
        &self,
        case: &mut CaseInstance,
        action: CaseAction,
        at: DateTime<Utc>,
        allocator: &mut dyn IdAllocator,
    ) -> Result<Vec<CaseEvent>, EngineError> {
        if case.definition_id != self.model.id {
            return Err(EngineError::DefinitionMismatch {
                case: case.definition_id.to_string(),
                engine: self.model.id.to_string(),
            });
        }
        let mut events = Vec::new();
        // Worker-driven `complete`/`terminate` transitions of this apply,
        // for the repetition phase (Table 8.8 re-evaluates the repetition
        // rule on exactly these transitions; `exit` never repeats).
        let mut terminal = Vec::new();
        match action {
            CaseAction::Enable(id) => self.dispatch_item(
                case,
                &id,
                PlanItemEvent::Enable,
                at,
                &mut events,
                &mut terminal,
            )?,
            CaseAction::Start(id) => {
                self.require_active(case)?;
                let event = match case.plan_item(&id).map(|item| item.state()) {
                    Some(PlanItemState::Available) => PlanItemEvent::Start,
                    _ => PlanItemEvent::ManualStart,
                };
                let emitted = case.dispatch_plan_item_event(&id, event, at)?;
                events.extend(emitted);
            }
            CaseAction::Complete(id) => self.dispatch_item(
                case,
                &id,
                PlanItemEvent::Complete,
                at,
                &mut events,
                &mut terminal,
            )?,
            CaseAction::Suspend(id) => self.dispatch_item(
                case,
                &id,
                PlanItemEvent::Suspend,
                at,
                &mut events,
                &mut terminal,
            )?,
            CaseAction::Resume(id) => self.dispatch_item(
                case,
                &id,
                PlanItemEvent::Resume,
                at,
                &mut events,
                &mut terminal,
            )?,
            CaseAction::Terminate(id) => self.dispatch_item(
                case,
                &id,
                PlanItemEvent::Terminate,
                at,
                &mut events,
                &mut terminal,
            )?,
            CaseAction::Disable(id) => self.dispatch_item(
                case,
                &id,
                PlanItemEvent::Disable,
                at,
                &mut events,
                &mut terminal,
            )?,
            CaseAction::ReEnable(id) => self.dispatch_item(
                case,
                &id,
                PlanItemEvent::Reenable,
                at,
                &mut events,
                &mut terminal,
            )?,
            CaseAction::Fault(id) => self.dispatch_item(
                case,
                &id,
                PlanItemEvent::Fault,
                at,
                &mut events,
                &mut terminal,
            )?,
            CaseAction::UserEvent(id) => {
                self.user_event(case, &id, at, &mut events, &mut terminal)?
            }
            CaseAction::TimerFired(id) => self.timer_fired(case, &id, at, &mut events)?,
            CaseAction::Plan { item, context } => {
                self.plan(case, item, context, at, &mut events, allocator)?
            }
            CaseAction::CaseFileCreate(item, value) => {
                let emitted = case.apply_case_file_transition(
                    &item,
                    CaseFileItemTransition::Create,
                    value,
                    at,
                )?;
                events.extend(emitted);
            }
            CaseAction::CaseFileUpdate(item, value) => {
                let emitted = case.apply_case_file_transition(
                    &item,
                    CaseFileItemTransition::Update,
                    value,
                    at,
                )?;
                events.extend(emitted);
            }
            CaseAction::CaseFileDelete(item) => {
                let emitted = case.apply_case_file_transition(
                    &item,
                    CaseFileItemTransition::Delete,
                    None,
                    at,
                )?;
                events.extend(emitted);
            }
            CaseAction::CaseFileReplace(item, value) => {
                let emitted = case.apply_case_file_transition(
                    &item,
                    CaseFileItemTransition::Replace,
                    value,
                    at,
                )?;
                events.extend(emitted);
            }
            CaseAction::SuspendCase => {
                self.require_active(case)?;
                let emitted = case.transition(CaseTransition::Suspend, at)?;
                events.extend(emitted);
            }
            CaseAction::ResumeCase => {
                let emitted = case.transition(CaseTransition::Resume, at)?;
                events.extend(emitted);
            }
            CaseAction::TerminateCase => {
                self.require_active(case)?;
                let emitted = case.transition(CaseTransition::Terminate, at)?;
                events.extend(emitted);
            }
            CaseAction::CompleteCase => {
                self.require_active(case)?;
                let blockers = self.completion_blockers(case)?;
                if !blockers.is_empty() {
                    return Err(EngineError::Transition(
                        TransitionError::CaseNotCompletable {
                            blocking: blockers.iter().map(|id| id.to_string()).collect(),
                        },
                    ));
                }
                let emitted = case.transition(CaseTransition::Complete, at)?;
                events.extend(emitted);
            }
        }
        self.run_to_quiescence(case, at, &mut events, &mut terminal, allocator)?;
        Ok(events)
    }

    /// The quiescence loop: replays the history into [`RunState`], then
    /// passes over sentry evaluation, stage-child activation, repetition
    /// successors, nested-stage auto-completion, case auto-completion, and
    /// composition-task execution until nothing fires.
    ///
    /// Composition-task execution runs *after* the auto-completion phases:
    /// an executor outcome (completion, fault, or mapped case file writes)
    /// is an event like any other, and only the *next* loop pass may fire
    /// the sentries it satisfies — so a milestone watching a completed
    /// ProcessTask occurs before the case auto-completes.
    fn run_to_quiescence(
        &self,
        case: &mut CaseInstance,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
        terminal: &mut Vec<PlanItemInstanceId>,
        allocator: &mut dyn IdAllocator,
    ) -> Result<(), EngineError> {
        let mut run = RunState::replay(&self.model.plan_model, case.history(), &self.on_part_index);
        // The restingstate guard registry for this apply's sentry if-part
        // firing decisions: one fallible guard per if-part-bearing sentry,
        // built fresh here (per apply, next to `RunState::replay`) because
        // `GuardRegistry` is neither `Clone` nor `Debug` and so cannot live
        // on the `Debug + Clone` engine. Its closures capture only the
        // immutable parsed `Expression`s — the case file reaches them via the
        // per-call context argument — so a fresh registry can never outlive
        // the case state it guards against.
        let if_part_registry = build_if_part_registry(&self.if_parts);
        // Task instances whose execution this apply already invoked (M2d):
        // an invocation that did not complete leaves the instance `Active`,
        // and replay-safe execution must not invoke it a second time.
        let mut executed = HashSet::new();
        // Criteria whose FALSE if-part this apply already recorded as
        // `SentryNotSatisfied` (opt-in): one record per criterion per apply.
        let mut reported_unsatisfied = HashSet::new();
        for _iteration in 0..=QUIESCENCE_LIMIT {
            if case.state() != CaseState::Active {
                return Ok(());
            }
            let progressed = self.evaluate_sentries(
                case,
                &mut run,
                &if_part_registry,
                &mut reported_unsatisfied,
                at,
                events,
            )? | self.activate_stage_children(case, &mut run, at, events)?
                | self.create_repetition_successors(
                    case, &mut run, at, events, terminal, allocator,
                )?
                | self.auto_complete_stages(case, &mut run, at, events, terminal)?
                | self.auto_complete_case(case, &mut run, at, events)?
                | self.execute_composition_tasks(
                    case,
                    &mut run,
                    at,
                    events,
                    &mut executed,
                    terminal,
                )?;
            if !progressed {
                return Ok(());
            }
        }
        Err(EngineError::DidNotQuiesce(QUIESCENCE_LIMIT))
    }

    /// The rule bookkeeping helper: `None` rule → `default` (Table 5.51),
    /// condition-less rule → TRUE, otherwise the FEEL condition evaluated
    /// against the current case file.
    ///
    /// Rule values are evaluated at decision time instead of being captured
    /// at `create` and maintained (Table 8.8's "SHOULD be maintained"): the
    /// engine keeps no per-instance mutable state, so every decision must be
    /// derivable from definition + history + case file. For the common
    /// monotone conditions the two readings agree.
    fn evaluate_rule(
        &self,
        case: &CaseInstance,
        rule: Option<&Rule>,
        default: bool,
    ) -> Result<bool, EngineError> {
        match rule {
            None => Ok(default),
            Some(rule) => match &rule.condition {
                None => Ok(true),
                Some(condition) => evaluate_expression(&self.model, case, condition),
            },
        }
    }

    /// The entry decision (§8.6.2, Table 8.8 `enable`/`start` rows): when an
    /// entry criterion fires — or Table 8.7's missing-entry-criterion TRUE —
    /// the ManualActivationRule is evaluated against the case file as it is
    /// at that moment. TRUE → `enable` (the instance waits in `Enabled` for
    /// a human); FALSE → `start` (the instance auto-activates).
    fn entry_decision(
        &self,
        case: &CaseInstance,
        definition_id: &PlanItemDefinitionId,
    ) -> Result<PlanItemEvent, EngineError> {
        let rule = self
            .model
            .plan_model
            .plan_items
            .get(definition_id)
            .and_then(|item| item.control.as_ref())
            .and_then(|control| control.manual_activation_rule.as_ref());
        let manual = self.evaluate_rule(case, rule, true)?;
        Ok(if manual {
            PlanItemEvent::Enable
        } else {
            PlanItemEvent::Start
        })
    }

    /// Whether the plan item definition is required (§8.6.3): its
    /// RequiredRule evaluates TRUE; absent rule → default FALSE.
    fn is_required(
        &self,
        case: &CaseInstance,
        definition_id: &PlanItemDefinitionId,
    ) -> Result<bool, EngineError> {
        let rule = self
            .model
            .plan_model
            .plan_items
            .get(definition_id)
            .and_then(|item| item.control.as_ref())
            .and_then(|control| control.required_rule.as_ref());
        self.evaluate_rule(case, rule, false)
    }

    /// Evaluates all fully accumulated, unconsumed, armed criteria until a
    /// full scan produces no firing.
    ///
    /// Firing emits [`CaseEvent::SentrySatisfied`] (one per criterion) and
    /// dispatches the criterion's effect: for entry criteria on Stage/Task
    /// the ManualActivationRule decides `enable` vs `start` (§8.6.2 — the
    /// rule is evaluated here, at the moment the sentry becomes TRUE);
    /// entry criteria on Milestone/EventListener dispatch `occur` (those
    /// kinds have no manual activation, Table 5.55); exit criteria dispatch
    /// `exit`. The if-part firing decision goes through the per-apply
    /// restingstate [`GuardRegistry`] (`if_part_registry`, one *fallible*
    /// guard per if-part-bearing sentry named `sentry:<id>`); a FALSE result
    /// — including a FEEL null such as a path into case file data that does
    /// not exist yet — leaves the accumulation intact for re-evaluation on
    /// later passes (spec-notes §8.2.1 default) and, when the engine records
    /// unsatisfied sentries, emits one [`CaseEvent::SentryNotSatisfied`] per
    /// criterion per apply; a genuine evaluation error (non-boolean result,
    /// parse failure, …) aborts the apply as [`EngineError::Expression`].
    fn evaluate_sentries(
        &self,
        case: &mut CaseInstance,
        run: &mut RunState,
        if_part_registry: &GuardRegistry,
        reported_unsatisfied: &mut HashSet<(PlanItemDefinitionId, SentryId)>,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) -> Result<bool, EngineError> {
        let mut progressed = false;
        loop {
            let mut fired = false;
            for sentry_id in self.model.plan_model.sentries.keys() {
                // On-part-less sentries are vacuously accumulated, so their
                // if-part is evaluated on every pass — including the first
                // pass of `start` (§8.5: an if-part-only sentry is satisfied
                // as soon as its if-part is TRUE).
                if !run.is_satisfied(sentry_id) {
                    continue;
                }
                let Some(criteria) = self.criteria_index.get(sentry_id) else {
                    continue;
                };
                for criterion in criteria {
                    if run.is_consumed(&criterion.owner, sentry_id) {
                        continue;
                    }
                    let Some(instance_id) =
                        Self::find_armed_instance(case, &criterion.owner, criterion.is_exit)
                    else {
                        continue;
                    };
                    let fires = if self.if_parts.contains_key(sentry_id) {
                        // The if-part firing decision: evaluate the sentry's
                        // fallible guard against the case file as it is right
                        // now. The context JSON is built at evaluation time
                        // (as the previous direct scope build was), so
                        // mid-scan case file updates stay visible; a guard
                        // error aborts the apply as `EngineError::Expression`
                        // and leaves the criterion unconsumed.
                        if_part_registry
                            .evaluate_fallible(
                                &if_part_guard_name(sentry_id),
                                &case_file_scope_json(&self.model, case),
                                &serde_json::Value::Null,
                            )
                            .map_err(|guard_error| map_guard_error(&guard_error))?
                    } else {
                        // Condition-less sentries fire unconditionally (the
                        // restingstate missing-guard default is TRUE, so a
                        // short-circuit here avoids a registry lookup and a
                        // fresh scope build for them).
                        true
                    };
                    if !fires {
                        if self.record_unsatisfied_sentries
                            && reported_unsatisfied
                                .insert((criterion.owner.clone(), sentry_id.clone()))
                        {
                            let unsatisfied = CaseEvent::SentryNotSatisfied {
                                case_id: case.id.clone(),
                                sentry: sentry_id.clone(),
                                plan_item: criterion.owner.clone(),
                            };
                            events.push(unsatisfied.clone());
                            case.record_engine_event(unsatisfied, at)?;
                        }
                        continue;
                    }
                    run.consume(&criterion.owner, sentry_id);
                    let satisfied = CaseEvent::SentrySatisfied {
                        case_id: case.id.clone(),
                        sentry: sentry_id.clone(),
                        plan_item: criterion.owner.clone(),
                    };
                    events.push(satisfied.clone());
                    // The history is the replay input, so the engine records
                    // its derived events through the core's sanctioned
                    // accessor (the history field is private) — the record
                    // carries the next sequence and this case's id.
                    case.record_engine_event(satisfied, at)?;
                    let event = match (
                        criterion.is_exit,
                        self.kind_classes.get(&criterion.owner).copied(),
                    ) {
                        (false, Some(PlanItemKindClass::StageTask)) => {
                            self.entry_decision(case, &criterion.owner)?
                        }
                        (false, _) => PlanItemEvent::Occur,
                        (true, _) => PlanItemEvent::Exit,
                    };
                    let emitted = case.dispatch_plan_item_event(&instance_id, event, at)?;
                    run.observe_all(&emitted, &self.on_part_index);
                    events.extend(emitted);
                    fired = true;
                }
            }
            if !fired {
                return Ok(progressed);
            }
            progressed = true;
        }
    }

    /// Applies the immediate entry decision (Table 8.7: missing entry
    /// criterion = TRUE) to the dormant, criterion-free children of every
    /// Active stage instance — including the root case plan (whose children
    /// are activated on the first pass of `start`) and repetition successors
    /// created during this apply. Deeper stages activate when they
    /// themselves are started.
    ///
    /// Stage/Task children go through the ManualActivationRule (`enable` vs
    /// `start`, §8.6.2). Milestone children have no ManualActivationRule
    /// (Table 5.51) and no lifecycle between Available and Completed, so a
    /// milestone without entry criteria `occur`s as soon as its stage is
    /// Active (Tables 8.7/8.11). EventListeners are left alone: they occur
    /// only through their user event or timer (§5.4.2).
    fn activate_stage_children(
        &self,
        case: &mut CaseInstance,
        run: &mut RunState,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) -> Result<bool, EngineError> {
        let mut progressed = false;
        let active_stages: Vec<PlanItemInstanceId> = case
            .plan_items
            .values()
            .filter(|instance| {
                instance.state() == PlanItemState::Active
                    && self.stages.contains_key(&instance.definition_id)
            })
            .map(|instance| instance.id.clone())
            .collect();
        for stage_id in active_stages {
            let Some(info) = case
                .plan_item(&stage_id)
                .and_then(|instance| self.stages.get(&instance.definition_id))
            else {
                continue;
            };
            for child_definition in &info.children {
                let Some(definition) = self.model.plan_model.plan_items.get(child_definition)
                else {
                    continue;
                };
                if !definition.entry_criteria.is_empty() {
                    continue;
                }
                let is_milestone = matches!(definition.kind, PlanItemKind::Milestone(_));
                if !is_milestone
                    && self.kind_classes.get(child_definition).copied()
                        != Some(PlanItemKindClass::StageTask)
                {
                    continue;
                }
                let dormant: Vec<PlanItemInstanceId> = case
                    .plan_items
                    .values()
                    .filter(|item| {
                        &item.definition_id == child_definition
                            && item.parent.as_ref() == Some(&stage_id)
                            && item.state() == PlanItemState::Available
                    })
                    .map(|item| item.id.clone())
                    .collect();
                for child_id in dormant {
                    let event = if is_milestone {
                        PlanItemEvent::Occur
                    } else {
                        self.entry_decision(case, child_definition)?
                    };
                    let emitted = case.dispatch_plan_item_event(&child_id, event, at)?;
                    run.observe_all(&emitted, &self.on_part_index);
                    events.extend(emitted);
                    progressed = true;
                }
            }
        }
        Ok(progressed)
    }

    /// Creates repetition successors (Table 8.8 `complete`/`terminate`
    /// rows, §8.6.4): an instance of a definition with **no entry criteria**
    /// whose repetition rule evaluates TRUE (against the current case file)
    /// gets a fresh `Available` successor of the same definition under the
    /// same parent; the successor then goes through the ordinary
    /// activation/entry flow.
    ///
    /// Scope decisions (documented in DESIGN.md): only Stage/Task items
    /// repeat on `complete`/`terminate` here — the entry-criterion-driven
    /// repetition path (§8.6.4, incl. milestones) needs per-instance
    /// criterion consumption plus arming windows and is deferred — and the
    /// `exit` transition never repeats (Table 8.8 has no repetition clause
    /// on its `exit` row), which is why eligibility is tracked at the
    /// dispatch sites rather than from `PlanItemTerminated` events, whose
    /// domain event merges `terminate` and `exit`.
    fn create_repetition_successors(
        &self,
        case: &mut CaseInstance,
        run: &mut RunState,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
        terminal: &mut Vec<PlanItemInstanceId>,
        allocator: &mut dyn IdAllocator,
    ) -> Result<bool, EngineError> {
        let mut progressed = false;
        for instance_id in terminal.drain(..) {
            let Some((definition_id, parent)) = case.plan_item(&instance_id).and_then(|instance| {
                if instance.state().is_terminal() {
                    instance
                        .parent
                        .clone()
                        .map(|parent| (instance.definition_id.clone(), parent))
                } else {
                    None
                }
            }) else {
                continue;
            };
            let Some(definition) = self.model.plan_model.plan_items.get(&definition_id) else {
                continue;
            };
            if !definition.entry_criteria.is_empty()
                || self.kind_classes.get(&definition_id).copied()
                    != Some(PlanItemKindClass::StageTask)
            {
                continue;
            }
            let rule = definition
                .control
                .as_ref()
                .and_then(|control| control.repetition_rule.as_ref());
            if !self.evaluate_rule(case, rule, false)? {
                continue;
            }
            let (_successor, created) = case.create_plan_item_instance_with_allocator(
                &self.model,
                &definition_id,
                &parent,
                at,
                allocator,
            )?;
            run.observe_all(&created, &self.on_part_index);
            events.extend(created);
            progressed = true;
        }
        Ok(progressed)
    }

    /// Auto-completes active nested stages (Table 8.12):
    ///
    /// - `auto_complete = true`: no child is `Active` (and — M1 refinement,
    ///   see DESIGN.md — no child `Enabled`/`Suspended` either), and every
    ///   **required** child is settled (`Disabled`/`Completed`/`Terminated`/
    ///   `Failed`). Non-required dormant `Available` children are abandoned.
    /// - `auto_complete = false`: no child open and all children settled.
    ///
    /// Required-ness is the RequiredRule evaluated against the current case
    /// file (§8.6.3, decision-time evaluation). The root stage is excluded —
    /// the case completes through [`Self::auto_complete_case`]. Completed
    /// stage instances are recorded as worker-completions for the repetition
    /// phase (Table 8.8 `complete` row).
    fn auto_complete_stages(
        &self,
        case: &mut CaseInstance,
        run: &mut RunState,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
        terminal: &mut Vec<PlanItemInstanceId>,
    ) -> Result<bool, EngineError> {
        let mut progressed = false;
        loop {
            let mut qualifying = Vec::new();
            for instance_id in case.plan_items.keys() {
                let Some(instance) = case.plan_item(instance_id) else {
                    continue;
                };
                if instance.parent.is_none() || instance.state() != PlanItemState::Active {
                    continue;
                }
                let Some(info) = self.stages.get(&instance.definition_id) else {
                    continue;
                };
                let children = case.children_of(instance_id);
                if self.stage_completion_allowed(case, info, &children)? {
                    qualifying.push(instance_id.clone());
                }
            }
            if qualifying.is_empty() {
                return Ok(progressed);
            }
            for instance_id in qualifying {
                let emitted =
                    case.dispatch_plan_item_event(&instance_id, PlanItemEvent::Complete, at)?;
                run.observe_all(&emitted, &self.on_part_index);
                events.extend(emitted);
                terminal.push(instance_id);
                progressed = true;
            }
        }
    }

    /// Whether the stage instance may complete now (Table 8.12, see
    /// [`Self::auto_complete_stages`]).
    fn stage_completion_allowed(
        &self,
        case: &CaseInstance,
        info: &StageInfo,
        children: &[PlanItemInstanceId],
    ) -> Result<bool, EngineError> {
        if !info.auto_complete {
            return Ok(!children.is_empty()
                && children.iter().all(|child| {
                    case.plan_item(child)
                        .is_some_and(|item| item.state().is_settled())
                }));
        }
        for child in children {
            let Some(item) = case.plan_item(child) else {
                return Ok(false);
            };
            let state = item.state();
            if matches!(
                state,
                PlanItemState::Active | PlanItemState::Enabled | PlanItemState::Suspended
            ) {
                return Ok(false);
            }
            if state.is_settled() {
                continue;
            }
            let definition_id = item.definition_id.clone();
            if self.is_required(case, &definition_id)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Auto-completes the case (Table 8.6 `complete`): when the plan model
    /// is `auto_complete` and no instance blocks completion, the core
    /// `complete` transition drives the root stage and mirrors
    /// [`CaseEvent::CaseCompleted`].
    fn auto_complete_case(
        &self,
        case: &mut CaseInstance,
        run: &mut RunState,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) -> Result<bool, EngineError> {
        if !self.model.plan_model.auto_complete || case.state() != CaseState::Active {
            return Ok(false);
        }
        if !self.completion_blockers(case)?.is_empty() {
            return Ok(false);
        }
        let emitted = case.transition(CaseTransition::Complete, at)?;
        run.observe_all(&emitted, &self.on_part_index);
        events.extend(emitted);
        Ok(true)
    }

    /// Instance ids that block case completion (Table 8.6 `complete` +
    /// §8.6.3): any non-root item that is `Active`/`Enabled`/`Suspended`, or
    /// that is **required** and not yet settled. Non-required dormant
    /// (`Available`) items are abandoned.
    fn completion_blockers(
        &self,
        case: &CaseInstance,
    ) -> Result<Vec<PlanItemInstanceId>, EngineError> {
        let mut blocking = Vec::new();
        for item in case.plan_items.values() {
            if item.parent.is_none() {
                continue;
            }
            let state = item.state();
            if matches!(
                state,
                PlanItemState::Active | PlanItemState::Enabled | PlanItemState::Suspended
            ) {
                blocking.push(item.id.clone());
                continue;
            }
            if !state.is_settled() && self.is_required(case, &item.definition_id)? {
                blocking.push(item.id.clone());
            }
        }
        Ok(blocking)
    }

    fn dispatch_item(
        &self,
        case: &mut CaseInstance,
        id: &PlanItemInstanceId,
        event: PlanItemEvent,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
        terminal: &mut Vec<PlanItemInstanceId>,
    ) -> Result<(), EngineError> {
        self.require_active(case)?;
        let emitted = case.dispatch_plan_item_event(id, event, at)?;
        events.extend(emitted);
        if matches!(event, PlanItemEvent::Complete | PlanItemEvent::Terminate) {
            terminal.push(id.clone());
        }
        Ok(())
    }

    fn require_active(&self, case: &CaseInstance) -> Result<(), EngineError> {
        if case.state() == CaseState::Active {
            Ok(())
        } else {
            Err(EngineError::CaseNotActive(case.state()))
        }
    }

    // ------------------------------------------------------------------
    // Task composition (M2d): blocking Process/Case/Decision task execution
    // via the pluggable TaskExecutor seam (§5.4.10.5–7, Table 8.8
    // `complete`/`fault` rows; see DESIGN.md "Task composition (M2d)")
    // ------------------------------------------------------------------

    /// The M2d task-execution phase: invokes the registered
    /// [`TaskExecutor`] for every Process/Case/Decision task instance that
    /// became `Active` during this apply — a
    /// [`CaseEvent::PlanItemStarted`] in `events` whose instance is still
    /// `Active` — and that has not been executed yet (`executed` set).
    ///
    /// Invocation happens synchronously, exactly once, inside `apply`, and
    /// its outcome is recorded as ordinary history events, so replay derives
    /// the same end state without re-invoking the executor (DESIGN.md). A
    /// completed invocation applies the output mappings (case file
    /// create/update events) and then completes the task (Table 8.8
    /// `complete`); a failed invocation faults it (`Active` → `Failed`,
    /// Table 8.8 `fault`, which never propagates); an invocation reporting
    /// `completed = false` leaves the instance `Active` — under the M2d
    /// synchronous-completion contract the caller supervises such in-flight
    /// executions (no engine-side polling; documented deferral). An
    /// activation without a registered executor makes the apply fail with
    /// [`EngineError::UnsupportedTask`].
    fn execute_composition_tasks(
        &self,
        case: &mut CaseInstance,
        run: &mut RunState,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
        executed: &mut HashSet<PlanItemInstanceId>,
        terminal: &mut Vec<PlanItemInstanceId>,
    ) -> Result<bool, EngineError> {
        let mut candidates: Vec<PlanItemInstanceId> = Vec::new();
        for event in events.iter() {
            let CaseEvent::PlanItemStarted { item, .. } = event else {
                continue;
            };
            if !executed.insert(item.clone()) {
                continue;
            }
            let still_active = case
                .plan_item(item)
                .is_some_and(|instance| instance.state() == PlanItemState::Active);
            if still_active {
                candidates.push(item.clone());
            }
        }
        let mut progressed = false;
        for instance_id in candidates {
            let Some(composition) = self.composition_of(case, &instance_id) else {
                continue;
            };
            let completed = self.invoke_task(case, run, &instance_id, composition, at, events)?;
            if completed {
                // Table 8.8 `complete`: a repetition-rule successor of a
                // no-entry-criteria task is created by the repetition phase
                // on the next loop pass.
                terminal.push(instance_id);
            }
            progressed = true;
        }
        Ok(progressed)
    }

    /// The composition payload of the plan item definition instantiating
    /// `instance_id`, if it is a Process/Case/Decision task.
    fn composition_of<'m>(
        &'m self,
        case: &CaseInstance,
        instance_id: &PlanItemInstanceId,
    ) -> Option<&'m TaskComposition> {
        let instance = case.plan_item(instance_id)?;
        let item = self
            .model
            .plan_model
            .plan_items
            .get(&instance.definition_id)?;
        match &item.kind {
            PlanItemKind::Task(TaskDefinition {
                composition: Some(composition),
                ..
            }) => Some(composition),
            _ => None,
        }
    }

    /// Invokes the executor for one composition task instance (M2d).
    ///
    /// Reads and transforms the input mappings, calls the registered
    /// executor, then records the outcome: output mappings are written as
    /// case file create/update transitions (respecting the create-before-
    /// update rule; the item is created when still in Ø), a completed task
    /// completes the instance, a failed invocation faults it.
    ///
    /// Returns `true` when the invocation completed the task instance (its
    /// `complete` transitions then feed the repetition phase).
    fn invoke_task(
        &self,
        case: &mut CaseInstance,
        run: &mut RunState,
        instance_id: &PlanItemInstanceId,
        composition: &TaskComposition,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) -> Result<bool, EngineError> {
        let Some(definition_id) = case
            .plan_item(instance_id)
            .map(|item| item.definition_id.clone())
        else {
            return Err(EngineError::Transition(TransitionError::UnknownInstance {
                id: instance_id.to_string(),
            }));
        };
        let mut inputs = Vec::new();
        for mapping in composition.mappings() {
            if mapping.direction != MappingDirection::Input {
                continue;
            }
            let mut value = self.input_mapping_value(case, instance_id, mapping)?;
            if let Some(transformation) = &mapping.transformation {
                value = self.transform_value(mapping, transformation, value)?;
            }
            inputs.push(ParameterValue {
                parameter: mapping.parameter.clone(),
                value: Some(value),
            });
        }
        let kind = composition.kind();
        let request = TaskRequest {
            case_id: case.id.clone(),
            instance_id: instance_id.clone(),
            definition_id,
            kind,
            reference: composition.reference().map(str::to_owned),
            is_blocking: composition.is_blocking(),
            inputs,
        };
        let Some(executor) = self.task_executors.get(&kind) else {
            return Err(EngineError::UnsupportedTask {
                kind,
                instance_id: instance_id.to_string(),
            });
        };
        let outcome = executor.execute(&request);
        match outcome {
            // The invocation failed: the task faults (Table 8.8 `fault`,
            // "exception or software failure"; §5.4.10.5–7 fault the task
            // when its reference cannot be resolved). `fault` never
            // propagates, so the case keeps running.
            Err(_error) => {
                let emitted =
                    case.dispatch_plan_item_event(instance_id, PlanItemEvent::Fault, at)?;
                run.observe_all(&emitted, &self.on_part_index);
                events.extend(emitted);
                Ok(false)
            }
            Ok(result) if result.completed => {
                self.apply_output_mappings(case, run, composition, &result.outputs, at, events)?;
                let emitted =
                    case.dispatch_plan_item_event(instance_id, PlanItemEvent::Complete, at)?;
                run.observe_all(&emitted, &self.on_part_index);
                events.extend(emitted);
                Ok(true)
            }
            // The invocation was launched but has not completed: the
            // blocking instance stays `Active`. M2d executes synchronously
            // and does not poll; supervising the in-flight invocation and
            // completing the instance later is the caller's concern
            // (documented deferral — see DESIGN.md).
            Ok(_) => Ok(false),
        }
    }

    /// Reads the case file value bound by an input mapping; an item that is
    /// not `Available` (not created yet, or discarded) makes the mapping
    /// unreadable ([`EngineError::TaskMapping`]).
    fn input_mapping_value(
        &self,
        case: &CaseInstance,
        instance_id: &PlanItemInstanceId,
        mapping: &ParameterMapping,
    ) -> Result<serde_json::Value, EngineError> {
        let unavailable = || {
            EngineError::TaskMapping(TaskMappingError::InputUnavailable {
                parameter: mapping.parameter.clone(),
                instance_id: instance_id.to_string(),
                case_file_item_id: mapping.case_file_item.to_string(),
            })
        };
        match case.case_file.item(&mapping.case_file_item) {
            Some(item) if item.state() == Some(CaseFileItemState::Available) => {
                item.value.clone().ok_or_else(unavailable)
            }
            _ => Err(unavailable()),
        }
    }

    /// Evaluates a mapping's optional FEEL transformation on the transferred
    /// value. The value is exposed in the evaluation scope under the mapping
    /// `parameter` name and under `value`.
    fn transform_value(
        &self,
        mapping: &ParameterMapping,
        transformation: &Expression,
        value: serde_json::Value,
    ) -> Result<serde_json::Value, EngineError> {
        let mut root = serde_json::Map::new();
        root.insert("value".to_owned(), value.clone());
        root.insert(mapping.parameter.clone(), value);
        let scope = feel_scope_from_json(&serde_json::Value::Object(root)).map_err(|err| {
            EngineError::Expression(cmmn_core::expression::ExpressionError::DataConversion {
                message: err.to_string(),
            })
        })?;
        Ok(transformation.evaluate_json(&scope)?)
    }

    /// Writes the result outputs of a completed invocation: every output
    /// mapping whose parameter is present in `outputs` writes the mapped
    /// value to its bound case file item — `create` while the item is still
    /// in Ø (the case file create-before-update rule), `update` otherwise.
    /// Unrecognized output parameters are ignored.
    fn apply_output_mappings(
        &self,
        case: &mut CaseInstance,
        run: &mut RunState,
        composition: &TaskComposition,
        outputs: &[ParameterValue],
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) -> Result<(), EngineError> {
        for mapping in composition.mappings() {
            if mapping.direction != MappingDirection::Output {
                continue;
            }
            let Some(value) = outputs
                .iter()
                .find(|output| output.parameter == mapping.parameter)
                .and_then(|output| output.value.clone())
            else {
                continue;
            };
            let value = match &mapping.transformation {
                Some(transformation) => self.transform_value(mapping, transformation, value)?,
                None => value,
            };
            // Respect the case file create-before-update rule: an item still
            // in Ø is created, an `Available` one updated. A discarded item
            // is rejected by the core transition (as is any write to a
            // terminal item), failing the apply.
            let created = case
                .case_file
                .item(&mapping.case_file_item)
                .is_some_and(|item| item.state().is_some());
            let transition = if created {
                CaseFileItemTransition::Update
            } else {
                CaseFileItemTransition::Create
            };
            let emitted = case.apply_case_file_transition(
                &mapping.case_file_item,
                transition,
                Some(value),
                at,
            )?;
            run.observe_all(&emitted, &self.on_part_index);
            events.extend(emitted);
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Timer event listeners (M2c, caller-driven; DESIGN.md "Timer event
    // listeners")
    // ------------------------------------------------------------------

    /// The currently armed timer deadlines of `case`: every Timer event
    /// listener instance that is listening right now (its state is
    /// `Available` and every ancestor stage instance is `Active`), paired
    /// with the instant its ISO-8601 duration elapses, ordered by deadline.
    ///
    /// A deadline is a pure function of the case state and history — no
    /// engine-side timer state exists. The arming rule is documented in
    /// DESIGN.md ("Timer event listeners"); in short: a listener becomes
    /// armed when it would be *created* per Table 8.11 — i.e. when its
    /// enclosing stage becomes `Active` (or the case starts, for children of
    /// the plan model) — and each `resume` from `Suspended` opens a fresh
    /// availability window that restarts the full duration. A scheduler can
    /// poll [`Self::due_timers`] and fire with
    /// [`CaseAction::TimerFired`].
    pub fn timer_deadlines(&self, case: &CaseInstance) -> Vec<(PlanItemInstanceId, DateTime<Utc>)> {
        let mut deadlines: Vec<(PlanItemInstanceId, DateTime<Utc>)> = case
            .plan_items
            .keys()
            .filter_map(|id| self.timer_due(case, id).map(|due| (id.clone(), due)))
            .collect();
        deadlines.sort_by_key(|(_, due)| *due);
        deadlines
    }

    /// The armed timer deadlines whose instant has passed: the timers an
    /// external scheduler may fire right now via
    /// [`CaseAction::TimerFired`] (at a
    /// timestamp at or after their deadline).
    pub fn due_timers(
        &self,
        case: &CaseInstance,
        at: DateTime<Utc>,
    ) -> Vec<(PlanItemInstanceId, DateTime<Utc>)> {
        self.timer_deadlines(case)
            .into_iter()
            .filter(|(_, due)| *due <= at)
            .collect()
    }

    /// Applies `CaseAction::UserEvent` (Table 8.11 `occur` for `User` event
    /// listeners, §5.4.2.2). Raises on instances that are not `User` event
    /// listeners: milestones fire through their entry criteria and timer
    /// listeners only through [`Self::timer_fired`].
    fn user_event(
        &self,
        case: &mut CaseInstance,
        id: &PlanItemInstanceId,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
        terminal: &mut Vec<PlanItemInstanceId>,
    ) -> Result<(), EngineError> {
        self.require_active(case)?;
        let Some(instance) = case.plan_item(id) else {
            return Err(EngineError::Transition(TransitionError::UnknownInstance {
                id: id.to_string(),
            }));
        };
        if !matches!(
            self.model.plan_model.plan_items.get(&instance.definition_id),
            Some(item) if matches!(item.kind, PlanItemKind::EventListener(EventListenerDefinition::User))
        ) {
            return Err(EngineError::UserEventOnNonUserListener {
                instance_id: id.to_string(),
            });
        }
        self.dispatch_item(case, id, PlanItemEvent::Occur, at, events, terminal)
    }

    /// Applies `CaseAction::TimerFired`: the duration of an armed Timer
    /// event listener has elapsed (Table 8.11 `occur`). Validates that the
    /// instance is an armed timer listener whose derived deadline `at` has
    /// reached, then dispatches the ordinary `occur` transition — the
    /// resulting [`CaseEvent::PlanItemOccurred`] flows into the sentry
    /// machinery like any other occurrence, so no separate event or replay
    /// bookkeeping is needed.
    fn timer_fired(
        &self,
        case: &mut CaseInstance,
        id: &PlanItemInstanceId,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) -> Result<(), EngineError> {
        self.require_active(case)?;
        let Some(instance) = case.plan_item(id) else {
            return Err(EngineError::Transition(TransitionError::UnknownInstance {
                id: id.to_string(),
            }));
        };
        if !self.timer_durations.contains_key(&instance.definition_id) {
            return Err(EngineError::Timer(TimerError::NotTimerListener {
                instance_id: id.to_string(),
            }));
        }
        let Some(deadline) = self.timer_due(case, id) else {
            let state = instance.state();
            let reason = if state != PlanItemState::Available {
                format!("its state is `{state:?}`, not `Available`")
            } else {
                "an ancestor stage instance is not `Active`".to_owned()
            };
            return Err(EngineError::Timer(TimerError::NotArmed {
                instance_id: id.to_string(),
                reason,
            }));
        };
        if at < deadline {
            return Err(EngineError::Timer(TimerError::NotDue {
                instance_id: id.to_string(),
                deadline,
                at,
            }));
        }
        let emitted = case.dispatch_plan_item_event(id, PlanItemEvent::Occur, at)?;
        events.extend(emitted);
        Ok(())
    }

    /// The deadline of the timer event listener instance `id`, if it is
    /// currently armed: its state is `Available`, its ancestor stage
    /// instances are all `Active`, and its definition carries a duration.
    ///
    /// The timer's start instant is the later of
    /// - the moment the instance's current `Available` window opened — its
    ///   `created_at`, or the timestamp of its most recent `resume` into
    ///   `Available` (its own, or via parent propagation) — and
    /// - the moment each currently-`Active` ancestor stage instance became
    ///   active (`started_at`), because the engine instantiates the whole
    ///   containment tree at case start while per Table 8.11 an event
    ///   listener is *created* when its parent stage becomes `Active`.
    ///
    /// `Suspended` instances are not armed, and every fresh entry into
    /// `Available` restarts the full duration — the documented M2c rule for
    /// the spec-silent suspension case (DESIGN.md).
    fn timer_due(&self, case: &CaseInstance, id: &PlanItemInstanceId) -> Option<DateTime<Utc>> {
        let instance = case.plan_item(id)?;
        if instance.state() != PlanItemState::Available {
            return None;
        }
        let duration = self.timer_durations.get(&instance.definition_id)?;
        let mut anchor = instance.created_at;
        for record in case.history().iter().rev() {
            if let CaseEvent::PlanItemResumed { item, .. } = &record.event
                && item == id
            {
                anchor = record.timestamp;
                break;
            }
        }
        let mut ancestor = instance.parent.clone();
        while let Some(parent_id) = ancestor {
            let parent = case.plan_item(&parent_id)?;
            if parent.state() != PlanItemState::Active {
                return None;
            }
            if let Some(started_at) = parent.started_at
                && started_at > anchor
            {
                anchor = started_at;
            }
            ancestor = parent.parent.clone();
        }
        anchor.checked_add_signed(*duration)
    }

    // ------------------------------------------------------------------
    // Discretionary planning (§8.7, Table 8.13)
    // ------------------------------------------------------------------

    /// Lists the discretionary items that may currently be planned into an
    /// `Active` stage instance (or `Active` user task instance, whose parent
    /// stage receives the planned occurrence).
    ///
    /// An item is offered only when every applicability rule of its planning
    /// table and of the item itself evaluates to TRUE against the current
    /// case file (Table 5.36). Authorized roles are advertised on the option
    /// but not enforced by the engine — role checking is the caller's (the
    /// engine has no actor concept). M2b scope: planning contexts other than
    /// `Active` instances (whose occurrences would only be instantiated when
    /// the context becomes `Active`) are deferred — see DESIGN.md.
    pub fn planning_options(
        &self,
        case: &CaseInstance,
    ) -> Result<Vec<PlanningOption>, EngineError> {
        let mut options = Vec::new();
        for instance in case.plan_items.values() {
            if instance.state() != PlanItemState::Active {
                continue;
            }
            let definition_id = &instance.definition_id;
            let Some(table_id) = self.table_by_context.get(definition_id) else {
                continue;
            };
            let Some(table) = self.model.plan_model.planning_tables.get(table_id) else {
                continue;
            };
            let table_holds = self.table_applies(case, table)?;
            if !table_holds {
                continue;
            }
            for item_id in &table.items {
                let Some(item) = self.model.plan_model.discretionary_items.get(item_id) else {
                    continue;
                };
                if !self.item_applies(case, item)? {
                    continue;
                }
                options.push(PlanningOption {
                    item: item.id.clone(),
                    name: item.name.clone(),
                    definition: item.definition_ref.clone(),
                    table: table.id.clone(),
                    context: instance.id.clone(),
                    authorized_roles: item.authorized_roles.clone(),
                });
            }
        }
        Ok(options)
    }

    /// Applies the discretionary `Plan` action: validates the context
    /// instance and item, evaluates applicability rules, and instantiates
    /// the referenced definition under the target stage instance (§8.7).
    fn plan(
        &self,
        case: &mut CaseInstance,
        item: DiscretionaryItemId,
        context: PlanItemInstanceId,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
        allocator: &mut dyn IdAllocator,
    ) -> Result<(), EngineError> {
        self.require_active(case)?;
        let Some(context_instance) = case.plan_item(&context) else {
            return Err(EngineError::Planning(PlanningError::UnknownContext {
                context_id: context.to_string(),
            }));
        };
        let context_definition = &context_instance.definition_id;
        if context_instance.state() != PlanItemState::Active {
            return Err(EngineError::Planning(PlanningError::ContextNotActive {
                context_id: context_definition.to_string(),
            }));
        }
        let Some(table_id) = self.table_by_context.get(context_definition).cloned() else {
            return Err(EngineError::Planning(PlanningError::ContextWithoutTable {
                context_id: context_definition.to_string(),
            }));
        };
        let Some(table) = self.model.plan_model.planning_tables.get(&table_id) else {
            return Err(EngineError::Planning(PlanningError::ContextWithoutTable {
                context_id: context_definition.to_string(),
            }));
        };
        if !self.table_applies(case, table)? {
            return Err(EngineError::Planning(PlanningError::ItemNotApplicable {
                item_id: item.to_string(),
            }));
        }
        let Some(discretionary) = self.model.plan_model.discretionary_items.get(&item) else {
            return Err(EngineError::Planning(
                PlanningError::UnknownDiscretionaryItem {
                    item_id: item.to_string(),
                },
            ));
        };
        if !table.items.contains(&item) {
            return Err(EngineError::Planning(PlanningError::ItemNotOffered {
                item_id: item.to_string(),
                table_id: table.id.to_string(),
            }));
        }
        if !self.item_applies(case, discretionary)? {
            return Err(EngineError::Planning(PlanningError::ItemNotApplicable {
                item_id: item.to_string(),
            }));
        }
        let definition_id = &discretionary.definition_ref;
        let Some(definition) = self.model.plan_model.plan_items.get(definition_id) else {
            return Err(EngineError::Planning(PlanningError::UnknownDefinition {
                item_id: item.to_string(),
                definition_id: definition_id.to_string(),
            }));
        };
        if !matches!(definition.kind, PlanItemKind::Task(_)) {
            return Err(EngineError::Planning(
                PlanningError::DefinitionNotPlanAble {
                    item_id: item.to_string(),
                    definition_id: definition_id.to_string(),
                },
            ));
        }
        // The target parent stage: for a Stage context it is the context
        // instance itself; for a User task context it is the task's parent
        // stage instance (§8.7: planned items are added to the parent stage).
        let parent = match table.context {
            PlanningTableContext::Stage(_) => Some(context.clone()),
            PlanningTableContext::HumanTask(_) => context_instance.parent.clone(),
        };
        let Some(parent) = parent else {
            return Err(EngineError::Planning(PlanningError::ContextWithoutParent {
                context_id: context_definition.to_string(),
            }));
        };
        let (instance, mut created) = case.create_plan_item_instance_with_allocator(
            &self.model,
            definition_id,
            &parent,
            at,
            allocator,
        )?;
        events.append(&mut created);
        let planned = CaseEvent::DiscretionaryItemPlanned {
            case_id: case.id.clone(),
            item: item.clone(),
            definition: definition_id.clone(),
            instance: instance.clone(),
            parent: parent.clone(),
        };
        events.push(planned.clone());
        // Engine-derived events enter the log through the core's sanctioned
        // accessor (the history field is private), keeping the sequence
        // contiguous with the instance creation recorded just above.
        case.record_engine_event(planned, at)?;
        // The planned occurrence follows the ordinary lifecycle: apply the
        // entry decision now (an occurrence with entry criteria waits armed).
        if definition.entry_criteria.is_empty() {
            let event = self.entry_decision(case, definition_id)?;
            let emitted = case.dispatch_plan_item_event(&instance, event, at)?;
            events.extend(emitted);
        }
        Ok(())
    }

    /// Whether the applicability rules of `table` all evaluate TRUE on the
    /// current case file (an empty rule set is always applicable).
    fn table_applies(
        &self,
        case: &CaseInstance,
        table: &cmmn_core::definition::PlanningTable,
    ) -> Result<bool, EngineError> {
        for rule_id in &table.applicability_rules {
            if !self.rule_holds(case, rule_id)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether the applicability rules of `item` all evaluate TRUE on the
    /// current case file.
    fn item_applies(
        &self,
        case: &CaseInstance,
        item: &cmmn_core::definition::DiscretionaryItem,
    ) -> Result<bool, EngineError> {
        for rule_id in &item.applicability_rules {
            if !self.rule_holds(case, rule_id)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Evaluates one applicability rule (a condition-less rule is TRUE).
    ///
    /// A rule whose expression cannot be evaluated against the current case
    /// file — typically because the case file item it reads has not been
    /// created yet — does not hold: applicability is a *gate*, and an
    /// unreadable condition must not make planning available (Table 5.38).
    fn rule_holds(
        &self,
        case: &CaseInstance,
        rule_id: &ApplicabilityRuleId,
    ) -> Result<bool, EngineError> {
        let Some(expression) = self.applicability.get(rule_id) else {
            return Ok(true);
        };
        match evaluate_expression(&self.model, case, expression) {
            Ok(holds) => Ok(holds),
            Err(EngineError::Expression(_)) => Ok(false),
            Err(other) => Err(other),
        }
    }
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

/// The ISO-8601 duration source of a Timer event listener definition kind,
/// if it is one.
fn timer_duration_iso(kind: &PlanItemKind) -> Option<&str> {
    match kind {
        PlanItemKind::EventListener(EventListenerDefinition::Timer {
            duration_iso: Some(source),
        }) => Some(source),
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use cmmn_core::definition::{
        CaseFileItemDefinition, CaseFileModel, CasePlanModel, EventListenerDefinition,
        MilestoneDefinition, Multiplicity, OnPart, PlanItemControl, PlanItemDefinition,
        PlanItemTransition, PlanningMode, Rule, Sentry, StageDefinition, TaskDefinition, TaskType,
    };
    use cmmn_core::expression::{ExpressionError, ExpressionLanguage};
    use cmmn_core::ids::{CaseDefinitionId, CaseFileItemId, CriterionId};
    use serde_json::json;

    const FIXTURE: &str = include_str!("../../cmmn-json/fixtures/trust-onboarding.case.json");

    fn t(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 5, 13, minute, 0).unwrap()
    }

    /// `t(0)` plus a linear minute offset (unbounded, unlike `t`).
    fn after(minutes: u64) -> DateTime<Utc> {
        t(0) + chrono::Duration::minutes(minutes as i64)
    }

    fn pid(id: &str) -> PlanItemDefinitionId {
        PlanItemDefinitionId::new(id)
    }

    fn criterion(id: &str, sentry: &str) -> cmmn_core::definition::Criterion {
        cmmn_core::definition::Criterion {
            id: CriterionId::new(id),
            sentry_ref: SentryId::new(sentry),
        }
    }

    /// A rule that always holds (no condition).
    fn rule_always() -> Rule {
        Rule { condition: None }
    }

    /// A rule with a FEEL condition evaluated against the case file.
    fn rule_feel(source: &str) -> Rule {
        Rule {
            condition: Some(Expression::parse(ExpressionLanguage::Feel, source).unwrap()),
        }
    }

    fn control_with(
        repetition: Option<Rule>,
        mar: Option<Rule>,
        required: Option<Rule>,
    ) -> PlanItemControl {
        PlanItemControl {
            manual_activation_rule: mar,
            required_rule: required,
            repetition_rule: repetition,
        }
    }

    fn with_control(mut item: PlanItemDefinition, control: PlanItemControl) -> PlanItemDefinition {
        item.control = Some(control);
        item
    }

    fn task(id: &str, entry: &[cmmn_core::definition::Criterion]) -> PlanItemDefinition {
        PlanItemDefinition {
            id: pid(id),
            name: id.to_owned(),
            kind: PlanItemKind::Task(TaskDefinition {
                task_type: TaskType::User,
                required_role: None,
                planning_mode: PlanningMode::None,
                composition: None,
            }),
            entry_criteria: entry.to_vec(),
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    fn task_with_exit(id: &str, exit: &[cmmn_core::definition::Criterion]) -> PlanItemDefinition {
        let mut item = task(id, &[]);
        item.exit_criteria = exit.to_vec();
        item
    }

    fn stage(id: &str, children: &[&str], auto_complete: bool) -> PlanItemDefinition {
        PlanItemDefinition {
            id: pid(id),
            name: id.to_owned(),
            kind: PlanItemKind::Stage(StageDefinition {
                children: children.iter().map(|child| pid(child)).collect(),
                auto_complete,
            }),
            entry_criteria: Vec::new(),
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    fn milestone(id: &str, entry: &[cmmn_core::definition::Criterion]) -> PlanItemDefinition {
        PlanItemDefinition {
            id: pid(id),
            name: id.to_owned(),
            kind: PlanItemKind::Milestone(MilestoneDefinition {}),
            entry_criteria: entry.to_vec(),
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    fn user_listener(id: &str) -> PlanItemDefinition {
        PlanItemDefinition {
            id: pid(id),
            name: id.to_owned(),
            kind: PlanItemKind::EventListener(EventListenerDefinition::User),
            entry_criteria: Vec::new(),
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    fn timer_listener(id: &str, duration_iso: &str) -> PlanItemDefinition {
        PlanItemDefinition {
            id: pid(id),
            name: id.to_owned(),
            kind: PlanItemKind::EventListener(EventListenerDefinition::Timer {
                duration_iso: Some(duration_iso.to_owned()),
            }),
            entry_criteria: Vec::new(),
            exit_criteria: Vec::new(),
            control: None,
        }
    }

    fn root(children: &[&str], auto_complete: bool) -> PlanItemDefinition {
        stage("root", children, auto_complete)
    }

    fn on_item(source: &str, event: PlanItemTransition) -> OnPart {
        OnPart::PlanItem {
            source: pid(source),
            event,
        }
    }

    fn on_cfi(source: &str, transition: CaseFileItemTransition) -> OnPart {
        OnPart::CaseFileItem {
            source: CaseFileItemId::new(source),
            transition,
        }
    }

    fn sentry(id: &str, on_parts: Vec<OnPart>, if_part: Option<Expression>) -> Sentry {
        Sentry {
            id: SentryId::new(id),
            on_parts,
            if_part,
        }
    }

    fn cfi_item(id: &str) -> CaseFileItemDefinition {
        CaseFileItemDefinition {
            id: CaseFileItemId::new(id),
            name: id.to_owned(),
            multiplicity: Multiplicity::ZeroOrOne,
            children: Vec::new(),
            properties: Vec::new(),
        }
    }

    fn definition(
        root_auto_complete: bool,
        plan_items: Vec<PlanItemDefinition>,
        sentries: Vec<Sentry>,
        case_file_items: Vec<CaseFileItemDefinition>,
    ) -> CaseDefinition {
        let mut items = IndexMap::new();
        for item in plan_items {
            items.insert(item.id.clone(), item);
        }
        let mut sentry_map = IndexMap::new();
        for entry in sentries {
            sentry_map.insert(entry.id.clone(), entry);
        }
        let mut cfi_map = IndexMap::new();
        let mut roots = Vec::new();
        for item in case_file_items {
            roots.push(item.id.clone());
            cfi_map.insert(item.id.clone(), item);
        }
        CaseDefinition {
            id: CaseDefinitionId::new("case_def"),
            name: "Test case".to_owned(),
            case_file_model: CaseFileModel {
                items: cfi_map,
                children: roots,
            },
            plan_model: CasePlanModel {
                id: pid("root"),
                name: "Root".to_owned(),
                plan_items: items,
                sentries: sentry_map,
                planning_tables: IndexMap::new(),
                discretionary_items: IndexMap::new(),
                applicability_rules: IndexMap::new(),
                auto_complete: root_auto_complete,
            },
            roles: IndexMap::new(),
        }
    }

    fn id_of(case: &CaseInstance, name: &str) -> PlanItemInstanceId {
        CaseEngine::find_instance(case, &pid(name)).unwrap()
    }

    fn act(
        engine: &CaseEngine,
        case: &mut CaseInstance,
        action: impl FnOnce(&CaseInstance) -> CaseAction,
        at: DateTime<Utc>,
    ) -> Result<Vec<CaseEvent>, EngineError> {
        let action = action(case);
        engine.apply(case, action, at)
    }

    fn plan_into(
        engine: &CaseEngine,
        case: &mut CaseInstance,
        item: &str,
        context: &str,
        at: DateTime<Utc>,
    ) -> Result<Vec<CaseEvent>, EngineError> {
        let action = CaseAction::Plan {
            item: cmmn_core::ids::DiscretionaryItemId::new(item),
            context: CaseEngine::find_instance(case, &pid(context)).unwrap(),
        };
        engine.apply(case, action, at)
    }

    fn state_of(case: &CaseInstance, name: &str) -> PlanItemState {
        case.plan_item(&id_of(case, name)).unwrap().state()
    }

    fn sentry_satisfied(events: &[CaseEvent], sentry: &str, owner: &str) -> bool {
        events.iter().any(|event| {
            matches!(event,
                CaseEvent::SentrySatisfied { sentry: s, plan_item: p, .. }
                    if *s == SentryId::new(sentry) && *p == pid(owner))
        })
    }

    fn satisfied_count(
        history: &[cmmn_core::event::CaseEventRecord],
        sentry: &str,
        owner: &str,
    ) -> usize {
        history
            .iter()
            .filter(|record| sentry_satisfied(std::slice::from_ref(&record.event), sentry, owner))
            .count()
    }

    #[test]
    fn sentry_with_two_on_parts_fires_only_when_both_satisfied() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_a", "task_b", "milestone_m"], false),
                task("task_a", &[]),
                task("task_b", &[]),
                milestone("milestone_m", &[criterion("crit_m", "sentry_ab")]),
            ],
            vec![sentry(
                "sentry_ab",
                vec![
                    on_item("task_a", PlanItemTransition::Complete),
                    on_item("task_b", PlanItemTransition::Complete),
                ],
                None,
            )],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "milestone_m"), PlanItemState::Available);

        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_a")),
            t(1),
        )
        .unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_a")),
            t(2),
        )
        .unwrap();
        assert_eq!(state_of(&case, "task_a"), PlanItemState::Completed);
        assert_eq!(state_of(&case, "milestone_m"), PlanItemState::Available);
        assert_eq!(
            satisfied_count(case.history(), "sentry_ab", "milestone_m"),
            0
        );

        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_b")),
            t(3),
        )
        .unwrap();
        let events = act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_b")),
            t(4),
        )
        .unwrap();
        assert!(sentry_satisfied(&events, "sentry_ab", "milestone_m"));
        assert!(events.iter().any(|event| matches!(event,
            CaseEvent::PlanItemOccurred { definition, .. } if *definition == pid("milestone_m"))));
        assert_eq!(state_of(&case, "milestone_m"), PlanItemState::Completed);
        assert_eq!(
            satisfied_count(case.history(), "sentry_ab", "milestone_m"),
            1
        );
    }

    #[test]
    fn false_if_part_persists_accumulation_and_refires_on_later_case_file_event() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_t"], false),
                task("task_t", &[criterion("crit_t", "sentry_data")]),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                Some(Expression::parse(ExpressionLanguage::Feel, "data.amount > 100").unwrap()),
            )],
            vec![cfi_item("data")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Available);

        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(
                    CaseFileItemId::new("data"),
                    Some(json!({ "amount": 0 })),
                ),
                t(1),
            )
            .unwrap();
        let events = engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(
                    CaseFileItemId::new("data"),
                    Some(json!({ "amount": 50 })),
                ),
                t(2),
            )
            .unwrap();
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, CaseEvent::SentrySatisfied { .. }))
        );
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Available);

        let events = engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(
                    CaseFileItemId::new("data"),
                    Some(json!({ "amount": 200 })),
                ),
                t(3),
            )
            .unwrap();
        assert!(sentry_satisfied(&events, "sentry_data", "task_t"));
        assert!(events.iter().any(|event| matches!(event,
            CaseEvent::PlanItemEnabled { definition, .. } if *definition == pid("task_t"))));
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);
    }

    #[test]
    fn criterion_is_one_shot_per_instance() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_a", "task_t"], false),
                task("task_a", &[]),
                task("task_t", &[criterion("crit_t", "sentry_data")]),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                None,
            )],
            vec![cfi_item("data")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();

        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(CaseFileItemId::new("data"), Some(json!("v0"))),
                t(1),
            )
            .unwrap();
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(CaseFileItemId::new("data"), Some(json!("v1"))),
                t(2),
            )
            .unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);
        assert_eq!(satisfied_count(case.history(), "sentry_data", "task_t"), 1);

        engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(CaseFileItemId::new("data"), Some(json!("v2"))),
                t(3),
            )
            .unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);
        assert_eq!(satisfied_count(case.history(), "sentry_data", "task_t"), 1);
    }

    /// The `data.score > 5` on-`data`-Update sentry entering `task_t`.
    fn score_gated_task(if_part: &str) -> CaseDefinition {
        definition(
            false,
            vec![
                root(&["task_t"], false),
                task("task_t", &[criterion("crit_t", "sentry_data")]),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                Some(Expression::parse(ExpressionLanguage::Feel, if_part).unwrap()),
            )],
            vec![cfi_item("data")],
        )
    }

    fn not_satisfied_count(events: &[CaseEvent]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, CaseEvent::SentryNotSatisfied { .. }))
            .count()
    }

    fn update_data(
        engine: &CaseEngine,
        case: &mut CaseInstance,
        value: serde_json::Value,
        at: DateTime<Utc>,
    ) -> Result<Vec<CaseEvent>, EngineError> {
        engine.apply(
            case,
            CaseAction::CaseFileUpdate(CaseFileItemId::new("data"), Some(value)),
            at,
        )
    }

    #[test]
    fn if_part_reading_a_missing_path_is_false_and_fires_once_the_data_arrives() {
        // Issue #6: an if-part reading a path that does not exist yet
        // (`data.score` while `data` has no `score`) evaluates to a FEEL
        // null, which is FALSE — not an engine error. A FALSE if-part keeps
        // the accumulation (spec-notes §8.2.1), so the same criterion fires
        // once `score` exists and satisfies the condition.
        let engine = CaseEngine::new(score_gated_task("data.score > 5")).unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(
                    CaseFileItemId::new("data"),
                    Some(json!({ "note": "x" })),
                ),
                t(1),
            )
            .unwrap();
        let events = update_data(&engine, &mut case, json!({ "note": "y" }), t(2)).unwrap();
        assert!(!sentry_satisfied(&events, "sentry_data", "task_t"));
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Available);
        assert_eq!(satisfied_count(case.history(), "sentry_data", "task_t"), 0);

        let events = update_data(
            &engine,
            &mut case,
            json!({ "note": "z", "score": 10 }),
            t(3),
        )
        .unwrap();
        assert!(sentry_satisfied(&events, "sentry_data", "task_t"));
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);
    }

    #[test]
    fn runtime_if_part_evaluation_error_aborts_the_apply_and_does_not_consume() {
        // A sentry if-part that evaluates to a non-boolean, non-null value
        // (`data.note` is a string) is an engine fault, NOT a FALSE gate:
        // the apply fails with `EngineError::Expression` and the criterion
        // stays unconsumed. Only a boolean FALSE or a FEEL null (missing
        // data) reads as FALSE. The if-part firing decision rides
        // restingstate's *fallible* guard channel (`sentry.rs`), whose guard
        // errors are downcast back to the original `ExpressionError` and
        // wrapped as `EngineError::Expression`.
        let engine = CaseEngine::new(score_gated_task("data.note")).unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(
                    CaseFileItemId::new("data"),
                    Some(json!({ "note": "x" })),
                ),
                t(1),
            )
            .unwrap();
        let error = update_data(&engine, &mut case, json!({ "note": "y" }), t(2)).unwrap_err();
        assert!(
            matches!(
                error,
                EngineError::Expression(ExpressionError::NotBoolean { .. })
            ),
            "{error:?}"
        );
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Available);
        assert_eq!(satisfied_count(case.history(), "sentry_data", "task_t"), 0);

        // Accumulation survived the failed evaluation: once the if-part
        // yields TRUE, the same criterion fires — the error neither consumed
        // the criterion nor wedged it shut.
        let events = update_data(&engine, &mut case, json!({ "note": true }), t(3)).unwrap();
        assert!(sentry_satisfied(&events, "sentry_data", "task_t"));
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);
    }

    #[test]
    fn if_part_only_sentry_on_an_absent_case_file_item_waits_without_failing() {
        // Issues #5/#6: an on-part-less sentry reading `flags.mode` while
        // `flags` has never been created neither fails `start` nor any later
        // apply; it fires once the data makes the if-part TRUE.
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_t"], false),
                task("task_t", &[criterion("crit_t", "sentry_flags")]),
            ],
            vec![sentry(
                "sentry_flags",
                Vec::new(),
                Some(Expression::parse(ExpressionLanguage::Feel, "flags.mode = \"go\"").unwrap()),
            )],
            vec![cfi_item("flags")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Available);

        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(
                    CaseFileItemId::new("flags"),
                    Some(json!({ "mode": "wait" })),
                ),
                t(1),
            )
            .unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Available);

        let events = engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(
                    CaseFileItemId::new("flags"),
                    Some(json!({ "mode": "go" })),
                ),
                t(2),
            )
            .unwrap();
        assert!(sentry_satisfied(&events, "sentry_flags", "task_t"));
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);
    }

    #[test]
    fn if_part_only_sentry_fires_at_start() {
        // Issue #5: an on-part-less sentry is satisfied as soon as its
        // if-part is TRUE (§8.5) — including at case start, before any case
        // file event has happened.
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_t"], false),
                task("task_t", &[criterion("crit_t", "sentry_now")]),
            ],
            vec![sentry(
                "sentry_now",
                Vec::new(),
                Some(Expression::parse(ExpressionLanguage::Feel, "1 < 2").unwrap()),
            )],
            Vec::new(),
        ))
        .unwrap();
        let (case, events) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert!(sentry_satisfied(&events, "sentry_now", "task_t"));
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);
        assert_eq!(satisfied_count(case.history(), "sentry_now", "task_t"), 1);
    }

    #[test]
    fn criterion_free_milestone_occurs_when_the_case_starts() {
        // Issue #4: a missing entry criterion is TRUE (Table 8.7), and a
        // milestone has no ManualActivationRule, so a criterion-free root
        // milestone occurs at start — observably, via `occur` on-parts.
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["milestone_m", "task_t"], false),
                milestone("milestone_m", &[]),
                task("task_t", &[criterion("crit_t", "sentry_m")]),
            ],
            vec![sentry(
                "sentry_m",
                vec![on_item("milestone_m", PlanItemTransition::Occur)],
                None,
            )],
            Vec::new(),
        ))
        .unwrap();
        let (case, events) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "milestone_m"), PlanItemState::Completed);
        assert!(events.iter().any(|event| matches!(
            event,
            CaseEvent::PlanItemOccurred { definition, .. } if *definition == pid("milestone_m")
        )));
        assert!(sentry_satisfied(&events, "sentry_m", "task_t"));
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);
    }

    #[test]
    fn criterion_free_milestone_in_a_nested_stage_occurs_when_the_stage_activates() {
        let mut stage_s = stage("stage_s", &["milestone_m"], false);
        stage_s.entry_criteria = vec![criterion("crit_s", "sentry_a")];
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_a", "stage_s"], false),
                task("task_a", &[]),
                stage_s,
                milestone("milestone_m", &[]),
            ],
            vec![sentry(
                "sentry_a",
                vec![on_item("task_a", PlanItemTransition::Complete)],
                None,
            )],
            Vec::new(),
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "milestone_m"), PlanItemState::Available);

        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_a")),
            t(1),
        )
        .unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_a")),
            t(2),
        )
        .unwrap();
        // The stage's entry criterion enabled it (MAR default TRUE); the
        // milestone waits until the stage is Active.
        assert_eq!(state_of(&case, "stage_s"), PlanItemState::Enabled);
        assert_eq!(state_of(&case, "milestone_m"), PlanItemState::Available);

        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "stage_s")),
            t(3),
        )
        .unwrap();
        assert_eq!(state_of(&case, "milestone_m"), PlanItemState::Completed);
    }

    #[test]
    fn required_criterion_free_milestone_does_not_block_case_completion() {
        let engine = CaseEngine::new(definition(
            true,
            vec![
                root(&["milestone_m"], true),
                with_control(
                    milestone("milestone_m", &[]),
                    control_with(None, None, Some(rule_always())),
                ),
            ],
            Vec::new(),
            Vec::new(),
        ))
        .unwrap();
        let (case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "milestone_m"), PlanItemState::Completed);
        assert_eq!(case.state(), CaseState::Completed);
    }

    #[test]
    fn unsatisfied_sentry_evaluations_are_not_recorded_by_default() {
        let engine = CaseEngine::new(score_gated_task("data.score > 5")).unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(CaseFileItemId::new("data"), Some(json!({}))),
                t(1),
            )
            .unwrap();
        let events = update_data(&engine, &mut case, json!({ "score": 1 }), t(2)).unwrap();
        assert_eq!(not_satisfied_count(&events), 0);
        let history: Vec<CaseEvent> = case.history().iter().map(|r| r.event.clone()).collect();
        assert_eq!(not_satisfied_count(&history), 0);
    }

    #[test]
    fn opt_in_records_one_unsatisfied_evaluation_per_criterion_per_apply() {
        // Issue #7: with recording enabled, a FALSE if-part on an armed,
        // accumulated criterion is recorded as `SentryNotSatisfied` — once
        // per apply even though the quiescence loop re-evaluates it on every
        // pass — both in the returned events and in the history. The record
        // changes no sentry state, including across a reload.
        let engine = CaseEngine::new(score_gated_task("data.score > 5"))
            .unwrap()
            .with_unsatisfied_sentry_recording(true);
        let (mut case, events) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        // Not yet accumulated (no `data` update): nothing evaluated.
        assert_eq!(not_satisfied_count(&events), 0);
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(CaseFileItemId::new("data"), Some(json!({}))),
                t(1),
            )
            .unwrap();

        let events = update_data(&engine, &mut case, json!({ "score": 1 }), t(2)).unwrap();
        assert_eq!(not_satisfied_count(&events), 1);
        assert!(events.iter().any(|event| matches!(
            event,
            CaseEvent::SentryNotSatisfied { sentry, plan_item, .. }
                if *sentry == SentryId::new("sentry_data") && *plan_item == pid("task_t")
        )));
        // A missing path is FALSE as well, and each apply records again.
        let events = update_data(&engine, &mut case, json!({}), t(3)).unwrap();
        assert_eq!(not_satisfied_count(&events), 1);

        // History == returned events: both records are in the log.
        let history: Vec<CaseEvent> = case.history().iter().map(|r| r.event.clone()).collect();
        assert_eq!(not_satisfied_count(&history), 2);
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Available);

        // Reload from the serialized snapshot; the criterion is still armed.
        let mut case: CaseInstance =
            serde_json::from_str(&serde_json::to_string(&case).unwrap()).unwrap();
        let events = update_data(&engine, &mut case, json!({ "score": 10 }), t(4)).unwrap();
        assert_eq!(not_satisfied_count(&events), 0);
        assert!(sentry_satisfied(&events, "sentry_data", "task_t"));
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);

        // Consumed: no further evaluations are recorded.
        let events = update_data(&engine, &mut case, json!({ "score": 0 }), t(5)).unwrap();
        assert_eq!(not_satisfied_count(&events), 0);
    }

    #[test]
    fn construction_rejects_invalid_feel_if_part() {
        let expression: Expression =
            serde_json::from_value(json!({ "language": "Feel", "source": "amount >" })).unwrap();
        let error = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_t"], false),
                task("task_t", &[criterion("crit_t", "sentry_data")]),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                Some(expression),
            )],
            vec![cfi_item("data")],
        ))
        .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Expression(ExpressionError::Parse { .. })
        ));
    }

    #[test]
    fn plan_item_actions_require_an_active_case() {
        let engine = CaseEngine::new(definition(
            false,
            vec![root(&["task_t"], false), task("task_t", &[])],
            vec![],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        engine
            .apply(&mut case, CaseAction::TerminateCase, t(1))
            .unwrap();
        assert_eq!(case.state(), CaseState::Terminated);
        let error = act(
            &engine,
            &mut case,
            |c| CaseAction::Enable(id_of(c, "task_t")),
            t(2),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            EngineError::CaseNotActive(CaseState::Terminated)
        ));
        let error = act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_t")),
            t(3),
        )
        .unwrap_err();
        assert!(matches!(
            error,
            EngineError::CaseNotActive(CaseState::Terminated)
        ));
    }

    #[test]
    fn exit_criterion_exits_an_active_task_via_user_event_listener() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_t", "listener_l"], false),
                task_with_exit("task_t", &[criterion("crit_exit", "sentry_l")]),
                user_listener("listener_l"),
            ],
            vec![sentry(
                "sentry_l",
                vec![on_item("listener_l", PlanItemTransition::Occur)],
                None,
            )],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);
        assert_eq!(state_of(&case, "listener_l"), PlanItemState::Available);

        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_t")),
            t(1),
        )
        .unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Active);

        let events = act(
            &engine,
            &mut case,
            |c| CaseAction::UserEvent(id_of(c, "listener_l")),
            t(2),
        )
        .unwrap();
        assert!(sentry_satisfied(&events, "sentry_l", "task_t"));
        assert!(events.iter().any(|event| matches!(event,
            CaseEvent::PlanItemTerminated { definition, .. } if *definition == pid("task_t"))));
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Terminated);
        assert_eq!(state_of(&case, "listener_l"), PlanItemState::Completed);
    }

    // ------------------------------------------------------------------
    // Timer event listeners (M2c, caller-driven; DESIGN.md "Timer event listeners")
    // ------------------------------------------------------------------

    #[test]
    fn root_timer_is_armed_at_start_and_due_timers_report_its_deadline() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_g", "timer_t"], false),
                task("task_g", &[criterion("crit_g", "sentry_go")]),
                timer_listener("timer_t", "PT1H"),
            ],
            vec![sentry(
                "sentry_go",
                vec![on_item("timer_t", PlanItemTransition::Occur)],
                None,
            )],
            vec![],
        ))
        .unwrap();
        let (case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "timer_t"), PlanItemState::Available);
        // A timer child of the plan model is armed as soon as the case
        // starts (its only ancestor, the root stage, is Active); the
        // deadline is the case start plus the duration.
        let deadlines = engine.timer_deadlines(&case);
        assert_eq!(deadlines.len(), 1);
        assert_eq!(deadlines[0].0, id_of(&case, "timer_t"));
        assert_eq!(deadlines[0].1, after(60));
        // `due_timers` filters on the caller's clock.
        assert!(engine.due_timers(&case, t(59)).is_empty());
        assert_eq!(engine.due_timers(&case, after(60)).len(), 1);
    }

    #[test]
    fn firing_before_the_deadline_is_rejected_and_after_it_occurs_and_cascades() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_g", "timer_t"], false),
                task("task_g", &[criterion("crit_g", "sentry_go")]),
                timer_listener("timer_t", "PT1H"),
            ],
            vec![sentry(
                "sentry_go",
                vec![on_item("timer_t", PlanItemTransition::Occur)],
                None,
            )],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        let timer = id_of(&case, "timer_t");

        // A premature fire is rejected and leaves the listener listening.
        let error = engine
            .apply(&mut case, CaseAction::TimerFired(timer.clone()), t(30))
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Timer(TimerError::NotDue { .. })
        ));
        assert_eq!(state_of(&case, "timer_t"), PlanItemState::Available);
        assert_eq!(state_of(&case, "task_g"), PlanItemState::Available);

        // At the deadline the timer elapses (`occur` → Completed) and the
        // ordinary sentry machinery fires the downstream entry criterion.
        let events = engine
            .apply(&mut case, CaseAction::TimerFired(timer), after(60))
            .unwrap();
        assert!(events.iter().any(|event| matches!(event,
            CaseEvent::PlanItemOccurred { definition, .. } if *definition == pid("timer_t"))));
        assert_eq!(state_of(&case, "timer_t"), PlanItemState::Completed);
        assert!(sentry_satisfied(&events, "sentry_go", "task_g"));
        assert_eq!(state_of(&case, "task_g"), PlanItemState::Enabled);

        // A second fire finds the completed listener disarmed.
        let timer = id_of(&case, "timer_t");
        let error = engine
            .apply(&mut case, CaseAction::TimerFired(timer), after(61))
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Timer(TimerError::NotArmed { .. })
        ));
    }

    #[test]
    fn timer_under_a_stage_arms_only_when_the_stage_becomes_active() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["stage_s"], false),
                stage("stage_s", &["timer_t"], false),
                timer_listener("timer_t", "PT10M"),
            ],
            vec![],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        // The engine instantiates the containment tree at case start, but
        // per Table 8.11 the listener is only *created* (and its clock only
        // starts) when the enclosing stage becomes Active.
        assert_eq!(state_of(&case, "stage_s"), PlanItemState::Enabled);
        assert_eq!(state_of(&case, "timer_t"), PlanItemState::Available);
        assert!(engine.timer_deadlines(&case).is_empty());
        assert!(engine.due_timers(&case, t(59)).is_empty());

        // The stage starts at t(5): the timer is armed with deadline t(15).
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "stage_s")),
            t(5),
        )
        .unwrap();
        assert_eq!(state_of(&case, "stage_s"), PlanItemState::Active);
        let deadlines = engine.timer_deadlines(&case);
        assert_eq!(deadlines.len(), 1);
        assert_eq!(deadlines[0].0, id_of(&case, "timer_t"));
        assert_eq!(deadlines[0].1, t(15));

        let timer = id_of(&case, "timer_t");
        let error = engine
            .apply(&mut case, CaseAction::TimerFired(timer.clone()), t(12))
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Timer(TimerError::NotDue { .. })
        ));
        engine
            .apply(&mut case, CaseAction::TimerFired(timer), t(15))
            .unwrap();
        assert_eq!(state_of(&case, "timer_t"), PlanItemState::Completed);
    }

    #[test]
    fn case_suspension_disarms_timers_and_resume_restarts_the_duration() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["timer_t"], false),
                timer_listener("timer_t", "PT30M"),
            ],
            vec![],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        let timer = id_of(&case, "timer_t");
        assert_eq!(engine.timer_deadlines(&case), vec![(timer.clone(), t(30))]);

        // Suspension suspends the listener: nothing is armed while the case
        // is Suspended, and plan item work (timer fires included) is
        // rejected.
        engine
            .apply(&mut case, CaseAction::SuspendCase, t(10))
            .unwrap();
        assert_eq!(state_of(&case, "timer_t"), PlanItemState::Suspended);
        assert!(engine.timer_deadlines(&case).is_empty());
        let error = engine
            .apply(&mut case, CaseAction::TimerFired(timer.clone()), t(31))
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::CaseNotActive(CaseState::Suspended)
        ));

        // Resuming at t(12) re-arms the listener from scratch: the full
        // duration restarts (documented M2c rule — the spec is silent on
        // timers across suspension), so the deadline moves to t(42).
        engine
            .apply(&mut case, CaseAction::ResumeCase, t(12))
            .unwrap();
        assert_eq!(state_of(&case, "timer_t"), PlanItemState::Available);
        assert_eq!(engine.timer_deadlines(&case), vec![(timer.clone(), t(42))]);
        let error = engine
            .apply(&mut case, CaseAction::TimerFired(timer.clone()), t(40))
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Timer(TimerError::NotDue { .. })
        ));
        engine
            .apply(&mut case, CaseAction::TimerFired(timer), t(42))
            .unwrap();
        assert_eq!(state_of(&case, "timer_t"), PlanItemState::Completed);
    }

    #[test]
    fn terminating_a_timer_listener_disarms_it() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["timer_t"], false),
                timer_listener("timer_t", "PT30M"),
            ],
            vec![],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Terminate(id_of(c, "timer_t")),
            t(5),
        )
        .unwrap();
        assert_eq!(state_of(&case, "timer_t"), PlanItemState::Terminated);
        assert!(engine.timer_deadlines(&case).is_empty());
        let timer = id_of(&case, "timer_t");
        let error = engine
            .apply(&mut case, CaseAction::TimerFired(timer), after(60))
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Timer(TimerError::NotArmed { .. })
        ));
    }

    #[test]
    fn user_events_and_timer_fires_respect_the_listener_kind() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["user_l", "timer_t", "milestone_m"], false),
                user_listener("user_l"),
                timer_listener("timer_t", "PT1H"),
                milestone("milestone_m", &[criterion("crit_m", "sentry_go")]),
            ],
            vec![sentry(
                "sentry_go",
                vec![on_item("user_l", PlanItemTransition::Occur)],
                None,
            )],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();

        // A user event cannot be raised on a timer listener (only its own
        // elapse fires it) or on a milestone (its entry criteria fire it).
        let timer_t = id_of(&case, "timer_t");
        let milestone_m = id_of(&case, "milestone_m");
        let error = engine
            .apply(&mut case, CaseAction::UserEvent(timer_t.clone()), t(1))
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::UserEventOnNonUserListener { ref instance_id }
                if instance_id == &timer_t.to_string()
        ));
        let error = engine
            .apply(&mut case, CaseAction::UserEvent(milestone_m.clone()), t(1))
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::UserEventOnNonUserListener { .. }
        ));

        // A timer fire cannot target a User listener, an unknown instance,
        // or a milestone.
        let user_l = id_of(&case, "user_l");
        let error = engine
            .apply(&mut case, CaseAction::TimerFired(user_l), after(60))
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Timer(TimerError::NotTimerListener { .. })
        ));
        let error = engine
            .apply(&mut case, CaseAction::TimerFired(milestone_m), after(60))
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Timer(TimerError::NotTimerListener { .. })
        ));
        let error = engine
            .apply(
                &mut case,
                CaseAction::TimerFired(PlanItemInstanceId::new("ghost")),
                after(60),
            )
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Transition(TransitionError::UnknownInstance { ref id }) if id == "ghost"
        ));

        // The right action on the right kind works: user event on the User
        // listener (its occurrence fires the milestone's entry criterion),
        // timer fire on the timer listener.
        let events = act(
            &engine,
            &mut case,
            |c| CaseAction::UserEvent(id_of(c, "user_l")),
            t(2),
        )
        .unwrap();
        assert!(events.iter().any(|event| matches!(event,
            CaseEvent::PlanItemOccurred { definition, .. } if *definition == pid("user_l"))));
        assert_eq!(state_of(&case, "user_l"), PlanItemState::Completed);
        assert_eq!(state_of(&case, "milestone_m"), PlanItemState::Completed);
        engine
            .apply(&mut case, CaseAction::TimerFired(timer_t), after(60))
            .unwrap();
        assert_eq!(state_of(&case, "timer_t"), PlanItemState::Completed);
    }

    #[test]
    fn engine_construction_parses_timer_durations_and_rejects_bad_ones() {
        let error = CaseEngine::new(definition(
            false,
            vec![root(&["timer_t"], false), timer_listener("timer_t", "PT1Y")],
            vec![],
            vec![],
        ))
        .unwrap_err();
        assert!(matches!(
            error,
            EngineError::TimerDuration { ref plan_item_id, .. } if plan_item_id == "timer_t"
        ));
        for bad in ["P1M", "garbage", "PT", "P", "PT0.0000001S"] {
            let error = CaseEngine::new(definition(
                false,
                vec![root(&["timer_t"], false), timer_listener("timer_t", bad)],
                vec![],
                vec![],
            ))
            .unwrap_err();
            assert!(matches!(error, EngineError::TimerDuration { .. }), "{bad}");
        }
        assert!(
            CaseEngine::new(definition(
                false,
                vec![
                    root(&["timer_t"], false),
                    timer_listener("timer_t", "P1DT12H"),
                ],
                vec![],
                vec![],
            ))
            .is_ok()
        );
    }

    #[test]
    fn timer_listener_without_a_duration_fails_validation() {
        let mut def = definition(
            false,
            vec![root(&["timer_t"], false), user_listener("timer_t")],
            vec![],
            vec![],
        );
        def.plan_model.plan_items.insert(
            pid("timer_t"),
            PlanItemDefinition {
                id: pid("timer_t"),
                name: "timer_t".to_owned(),
                kind: PlanItemKind::EventListener(EventListenerDefinition::Timer {
                    duration_iso: None,
                }),
                entry_criteria: Vec::new(),
                exit_criteria: Vec::new(),
                control: None,
            },
        );
        let error = CaseEngine::new(def).unwrap_err();
        assert!(matches!(
            error,
            EngineError::Definition(cmmn_core::definition::DefinitionError::TimerDurationMissing {
                ref plan_item_id
            }) if plan_item_id == "timer_t"
        ));
    }

    #[test]
    fn stage_activation_enables_children_and_cascades_to_case_completion() {
        let engine = CaseEngine::new(definition(
            true,
            vec![
                root(&["stage_s"], true),
                stage("stage_s", &["task_c"], true),
                task("task_c", &[]),
            ],
            vec![],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "stage_s"), PlanItemState::Enabled);
        assert_eq!(state_of(&case, "task_c"), PlanItemState::Available);

        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "stage_s")),
            t(1),
        )
        .unwrap();
        assert_eq!(state_of(&case, "stage_s"), PlanItemState::Active);
        assert_eq!(state_of(&case, "task_c"), PlanItemState::Enabled);

        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_c")),
            t(2),
        )
        .unwrap();
        let events = act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_c")),
            t(3),
        )
        .unwrap();
        assert_eq!(state_of(&case, "task_c"), PlanItemState::Completed);
        assert!(events.iter().any(|event| matches!(event,
            CaseEvent::PlanItemCompleted { definition, .. } if *definition == pid("stage_s"))));
        assert!(
            events
                .iter()
                .any(|event| matches!(event, CaseEvent::CaseCompleted { .. }))
        );
        assert_eq!(case.state(), CaseState::Completed);
    }

    #[test]
    fn fixture_scope_resolves_count_trustees_under_id_and_name_keys() {
        let model = cmmn_json::deserialize_case_definition(FIXTURE).unwrap();
        let engine = CaseEngine::new(model).unwrap();
        let (mut case, _) = engine.start(CaseId::new("trust_1"), t(0)).unwrap();
        assert_eq!(
            state_of(&case, "identify_trustees"),
            PlanItemState::Available
        );
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(CaseFileItemId::new("trustees"), Some(json!([]))),
                t(1),
            )
            .unwrap();
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(
                    CaseFileItemId::new("trustees"),
                    Some(json!([
                        { "fullName": "Trustee One", "idNumber": "T-1" },
                        { "fullName": "Trustee Two", "idNumber": "T-2" }
                    ])),
                ),
                t(2),
            )
            .unwrap();
        for source in ["count(trustees) > 0", "count(Trustees) > 0"] {
            let expression = Expression::parse(ExpressionLanguage::Feel, source).unwrap();
            assert!(
                evaluate_expression(&engine.model, &case, &expression).unwrap(),
                "{source}"
            );
        }
        let negative = Expression::parse(ExpressionLanguage::Feel, "count(trustees) > 2").unwrap();
        assert!(!evaluate_expression(&engine.model, &case, &negative).unwrap());
        assert_eq!(state_of(&case, "identify_trustees"), PlanItemState::Enabled);
    }

    #[test]
    fn engine_rejects_a_case_from_a_different_definition() {
        let engine = CaseEngine::new(definition(
            false,
            vec![root(&["task_t"], false), task("task_t", &[])],
            vec![],
            vec![],
        ))
        .unwrap();
        let fixture_model = cmmn_json::deserialize_case_definition(FIXTURE).unwrap();
        let fixture_engine = CaseEngine::new(fixture_model).unwrap();
        let (mut case, _) = fixture_engine.start(CaseId::new("c1"), t(0)).unwrap();
        let error = engine
            .apply(&mut case, CaseAction::CompleteCase, t(1))
            .unwrap_err();
        assert!(matches!(error, EngineError::DefinitionMismatch { .. }));
    }

    // ------------------------------------------------------------------
    // ManualActivationRule (Feature 2, §8.6.2 / Table 8.8)
    // ------------------------------------------------------------------

    /// All instances of a definition.
    fn instances_of(case: &CaseInstance, name: &str) -> Vec<PlanItemInstanceId> {
        case.plan_items
            .values()
            .filter(|item| item.definition_id == pid(name))
            .map(|item| item.id.clone())
            .collect()
    }

    /// Instances of a definition currently in `state`.
    fn instances_in(
        case: &CaseInstance,
        name: &str,
        state: PlanItemState,
    ) -> Vec<PlanItemInstanceId> {
        case.plan_items
            .values()
            .filter(|item| item.definition_id == pid(name) && item.state() == state)
            .map(|item| item.id.clone())
            .collect()
    }

    #[test]
    fn mar_default_true_entry_enables_and_human_start_activates() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_a", "task_t"], false),
                task("task_a", &[]),
                task("task_t", &[criterion("crit_t", "sentry_data")]),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                None,
            )],
            vec![cfi_item("data")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Available);

        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(CaseFileItemId::new("data"), Some(json!("v"))),
                t(1),
            )
            .unwrap();
        let events = engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(CaseFileItemId::new("data"), Some(json!("v2"))),
                t(2),
            )
            .unwrap();
        // MAR default TRUE (Table 5.51): the entry fires → `enable`.
        assert!(events.iter().any(|event| matches!(event,
            CaseEvent::PlanItemEnabled { definition, .. } if *definition == pid("task_t"))));
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);

        // The human path: manual start from Enabled.
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_t")),
            t(3),
        )
        .unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Active);
    }

    #[test]
    fn mar_rule_false_entry_starts_directly() {
        // §8.6.2: MAR FALSE at the moment the entry fires → the instance
        // transitions Available → Active (`start`), not Enabled and not a
        // lingering Available.
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_a", "task_t"], false),
                task("task_a", &[]),
                with_control(
                    task("task_t", &[criterion("crit_t", "sentry_data")]),
                    control_with(None, Some(rule_feel("false")), None),
                ),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                None,
            )],
            vec![cfi_item("data")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Available);

        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(CaseFileItemId::new("data"), Some(json!("v"))),
                t(1),
            )
            .unwrap();
        let events = engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(CaseFileItemId::new("data"), Some(json!("v2"))),
                t(2),
            )
            .unwrap();
        assert!(sentry_satisfied(&events, "sentry_data", "task_t"));
        assert!(events.iter().any(|event| matches!(event,
            CaseEvent::PlanItemStarted { definition, .. } if *definition == pid("task_t"))));
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Active);
    }

    #[test]
    fn mar_rule_conditions_are_evaluated_at_fire_time() {
        // Two tasks share one trigger; their MAR conditions read the case
        // file as it is at the moment the sentry fires.
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_manual", "task_auto"], false),
                with_control(
                    task("task_manual", &[criterion("crit_m", "sentry_data")]),
                    control_with(None, Some(rule_feel("config.auto_launch")), None),
                ),
                with_control(
                    task("task_auto", &[criterion("crit_a", "sentry_data")]),
                    control_with(None, Some(rule_feel("not(config.auto_launch)")), None),
                ),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("config", CaseFileItemTransition::Update)],
                None,
            )],
            vec![cfi_item("config")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();

        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(
                    CaseFileItemId::new("config"),
                    Some(json!({ "auto_launch": true })),
                ),
                t(1),
            )
            .unwrap();
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(
                    CaseFileItemId::new("config"),
                    Some(json!({ "auto_launch": true })),
                ),
                t(2),
            )
            .unwrap();
        assert_eq!(state_of(&case, "task_manual"), PlanItemState::Enabled);
        assert_eq!(state_of(&case, "task_auto"), PlanItemState::Active);
    }

    #[test]
    fn mar_false_unconditional_child_starts_when_its_stage_activates() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["stage_s"], false),
                stage("stage_s", &["task_c"], false),
                with_control(
                    task("task_c", &[]),
                    control_with(None, Some(rule_feel("false")), None),
                ),
            ],
            vec![],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "task_c"), PlanItemState::Available);

        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "stage_s")),
            t(1),
        )
        .unwrap();
        // Table 8.7 create semantics: missing entry criterion = TRUE, MAR
        // FALSE → the child starts right away.
        assert_eq!(state_of(&case, "task_c"), PlanItemState::Active);
    }

    #[test]
    fn human_can_enable_an_available_item_whose_criterion_has_not_fired() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_t"], false),
                task("task_t", &[criterion("crit_t", "sentry_data")]),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                None,
            )],
            vec![cfi_item("data")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Available);
        act(
            &engine,
            &mut case,
            |c| CaseAction::Enable(id_of(c, "task_t")),
            t(1),
        )
        .unwrap();
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Enabled);
    }

    // ------------------------------------------------------------------
    // RequiredRule (Feature 3, §8.6.3 / Table 8.12)
    // ------------------------------------------------------------------

    #[test]
    fn required_available_child_blocks_stage_and_case_completion() {
        let engine = CaseEngine::new(definition(
            true,
            vec![
                root(&["stage_s"], true),
                stage("stage_s", &["task_req"], true),
                with_control(
                    task("task_req", &[criterion("crit_req", "sentry_data")]),
                    control_with(None, None, Some(rule_always())),
                ),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                None,
            )],
            vec![cfi_item("data")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "stage_s")),
            t(1),
        )
        .unwrap();
        // The required child is dormant (Available): it blocks its stage.
        assert_eq!(state_of(&case, "task_req"), PlanItemState::Available);
        assert_eq!(state_of(&case, "stage_s"), PlanItemState::Active);
        assert_eq!(case.state(), CaseState::Active);
    }

    #[test]
    fn required_child_settling_unblocks_completion() {
        let engine = CaseEngine::new(definition(
            true,
            vec![
                root(&["stage_s"], true),
                stage("stage_s", &["task_req"], true),
                with_control(
                    task("task_req", &[criterion("crit_req", "sentry_data")]),
                    control_with(None, None, Some(rule_always())),
                ),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                None,
            )],
            vec![cfi_item("data")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "stage_s")),
            t(1),
        )
        .unwrap();

        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(CaseFileItemId::new("data"), Some(json!("v"))),
                t(2),
            )
            .unwrap();
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(CaseFileItemId::new("data"), Some(json!("v2"))),
                t(3),
            )
            .unwrap();
        assert_eq!(state_of(&case, "task_req"), PlanItemState::Enabled);
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_req")),
            t(4),
        )
        .unwrap();
        let events = act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_req")),
            t(5),
        )
        .unwrap();
        // The required child is Completed → stage and case complete.
        assert_eq!(state_of(&case, "stage_s"), PlanItemState::Completed);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, CaseEvent::CaseCompleted { .. }))
        );
        assert_eq!(case.state(), CaseState::Completed);
    }

    #[test]
    fn non_required_available_child_is_abandoned() {
        let engine = CaseEngine::new(definition(
            true,
            vec![
                root(&["stage_s", "task_g"], true),
                stage("stage_s", &["task_opt"], true),
                task("task_opt", &[criterion("crit_opt", "sentry_data")]),
                task("task_g", &[]),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                None,
            )],
            vec![cfi_item("data")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "stage_s")),
            t(1),
        )
        .unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_g")),
            t(2),
        )
        .unwrap();
        let events = act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_g")),
            t(3),
        )
        .unwrap();
        // The never-fired non-required child stays Available (abandoned) and
        // does not block stage or case completion.
        assert_eq!(state_of(&case, "task_opt"), PlanItemState::Available);
        assert_eq!(state_of(&case, "stage_s"), PlanItemState::Completed);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, CaseEvent::CaseCompleted { .. }))
        );
    }

    #[test]
    fn complete_case_reports_required_blockers() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_req"], false),
                with_control(
                    task("task_req", &[criterion("crit_req", "sentry_data")]),
                    control_with(None, None, Some(rule_always())),
                ),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                None,
            )],
            vec![cfi_item("data")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        let error = act(&engine, &mut case, |_| CaseAction::CompleteCase, t(1)).unwrap_err();
        match error {
            EngineError::Transition(TransitionError::CaseNotCompletable { blocking }) => {
                assert_eq!(blocking, vec![id_of(&case, "task_req").to_string()]);
            }
            other => panic!("expected CaseNotCompletable, got: {other:?}"),
        }
    }

    #[test]
    fn required_milestone_blocks_case_completion_until_it_occurs() {
        let engine = CaseEngine::new(definition(
            true,
            vec![
                root(&["task_g", "milestone_m"], true),
                task("task_g", &[]),
                with_control(
                    milestone("milestone_m", &[criterion("crit_m", "sentry_data")]),
                    control_with(None, None, Some(rule_always())),
                ),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                None,
            )],
            vec![cfi_item("data")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_g")),
            t(1),
        )
        .unwrap();
        let _ = act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_g")),
            t(2),
        )
        .unwrap();
        // Everything else is settled but the required milestone is still
        // Available: the case must not complete.
        assert_eq!(state_of(&case, "task_g"), PlanItemState::Completed);
        assert_eq!(state_of(&case, "milestone_m"), PlanItemState::Available);
        assert_eq!(case.state(), CaseState::Active);
    }

    // ------------------------------------------------------------------
    // RepetitionRule (Feature 4, §8.6.4 / Table 8.8)
    // ------------------------------------------------------------------

    #[test]
    fn repetition_creates_a_successor_on_complete() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_r"], false),
                with_control(
                    task("task_r", &[]),
                    control_with(Some(rule_always()), None, None),
                ),
            ],
            vec![],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(instances_of(&case, "task_r").len(), 1);
        assert_eq!(state_of(&case, "task_r"), PlanItemState::Enabled);

        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_r")),
            t(1),
        )
        .unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_r")),
            t(2),
        )
        .unwrap();
        // The predecessor is Completed; a fresh successor went through the
        // ordinary entry flow (MAR default TRUE → Enabled).
        assert_eq!(instances_of(&case, "task_r").len(), 2);
        assert_eq!(
            instances_in(&case, "task_r", PlanItemState::Completed).len(),
            1
        );
        assert_eq!(
            instances_in(&case, "task_r", PlanItemState::Enabled).len(),
            1
        );

        // Completing the successor repeats again (rule always TRUE).
        let successor = instances_in(&case, "task_r", PlanItemState::Enabled)[0].clone();
        engine
            .apply(&mut case, CaseAction::Start(successor.clone()), t(3))
            .unwrap();
        engine
            .apply(&mut case, CaseAction::Complete(successor), t(4))
            .unwrap();
        assert_eq!(instances_of(&case, "task_r").len(), 3);
    }

    #[test]
    fn repetition_condition_bounds_the_successor_chain() {
        // The classic `count(completed_reviews) < 3` pattern: the repetition
        // rule is re-evaluated against the current case file at every
        // completion, so the chain terminates.
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_r"], false),
                with_control(
                    task("task_r", &[]),
                    control_with(Some(rule_feel("count(reviews) < 3")), None, None),
                ),
            ],
            vec![],
            vec![cfi_item("reviews")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(CaseFileItemId::new("reviews"), Some(json!([]))),
                t(1),
            )
            .unwrap();

        for round in 0..3u32 {
            let id = instances_in(&case, "task_r", PlanItemState::Enabled)[0].clone();
            engine
                .apply(&mut case, CaseAction::Start(id), t(2 + round * 3))
                .unwrap();
            engine
                .apply(
                    &mut case,
                    CaseAction::CaseFileUpdate(
                        CaseFileItemId::new("reviews"),
                        Some(json!(vec!["r"; (round + 1) as usize])),
                    ),
                    t(3 + round * 3),
                )
                .unwrap();
            let active = instances_in(&case, "task_r", PlanItemState::Active)[0].clone();
            engine
                .apply(&mut case, CaseAction::Complete(active), t(4 + round * 3))
                .unwrap();
        }
        // Three instances total, all completed; the rule (count < 3) now
        // evaluates FALSE so no fourth successor is created.
        assert_eq!(instances_of(&case, "task_r").len(), 3);
        assert_eq!(
            instances_in(&case, "task_r", PlanItemState::Completed).len(),
            3
        );
        assert_eq!(
            instances_in(&case, "task_r", PlanItemState::Enabled).len(),
            0
        );
    }

    #[test]
    fn no_repetition_no_successor() {
        let engine = CaseEngine::new(definition(
            false,
            vec![root(&["task_t"], false), task("task_t", &[])],
            vec![],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_t")),
            t(1),
        )
        .unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_t")),
            t(2),
        )
        .unwrap();
        assert_eq!(instances_of(&case, "task_t").len(), 1);
        assert_eq!(state_of(&case, "task_t"), PlanItemState::Completed);
    }

    #[test]
    fn repetition_on_terminate_creates_a_successor() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_r"], false),
                with_control(
                    task("task_r", &[]),
                    control_with(Some(rule_always()), None, None),
                ),
            ],
            vec![],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_r")),
            t(1),
        )
        .unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Terminate(id_of(c, "task_r")),
            t(2),
        )
        .unwrap();
        // Table 8.8 `terminate` row re-evaluates repetition like `complete`.
        assert_eq!(instances_of(&case, "task_r").len(), 2);
        assert_eq!(
            instances_in(&case, "task_r", PlanItemState::Terminated).len(),
            1
        );
        assert_eq!(
            instances_in(&case, "task_r", PlanItemState::Enabled).len(),
            1
        );
    }

    #[test]
    fn repetition_with_mar_false_successor_starts_directly() {
        // §8.6.4: the successor "moves from the Available state to either
        // Active or Enabled state depending on the ManualActivationRule" —
        // MAR FALSE → Active.
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_r"], false),
                with_control(
                    task("task_r", &[]),
                    control_with(Some(rule_always()), Some(rule_feel("false")), None),
                ),
            ],
            vec![],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "task_r"), PlanItemState::Active);
        act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_r")),
            t(1),
        )
        .unwrap();
        assert_eq!(instances_of(&case, "task_r").len(), 2);
        assert_eq!(
            instances_in(&case, "task_r", PlanItemState::Active).len(),
            1
        );
    }

    #[test]
    fn repeated_required_child_blocks_stage_until_settled() {
        let engine = CaseEngine::new(definition(
            true,
            vec![
                root(&["stage_s"], true),
                stage("stage_s", &["task_rr"], true),
                with_control(
                    task("task_rr", &[]),
                    control_with(
                        Some(rule_feel("count(rounds) < 2")),
                        None,
                        Some(rule_always()),
                    ),
                ),
            ],
            vec![],
            vec![cfi_item("rounds")],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "stage_s")),
            t(1),
        )
        .unwrap();
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(CaseFileItemId::new("rounds"), Some(json!([]))),
                t(2),
            )
            .unwrap();

        // First completion → successor; the required successor (Enabled)
        // keeps the auto-complete stage open.
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_rr")),
            t(3),
        )
        .unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_rr")),
            t(4),
        )
        .unwrap();
        assert_eq!(instances_of(&case, "task_rr").len(), 2);
        assert_eq!(state_of(&case, "stage_s"), PlanItemState::Active);

        // Second and final round: settle the successor, rule turns FALSE.
        let successor = instances_in(&case, "task_rr", PlanItemState::Enabled)[0].clone();
        engine
            .apply(&mut case, CaseAction::Start(successor.clone()), t(5))
            .unwrap();
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(
                    CaseFileItemId::new("rounds"),
                    Some(json!(["r1", "r2"])),
                ),
                t(6),
            )
            .unwrap();
        let events = engine
            .apply(&mut case, CaseAction::Complete(successor), t(7))
            .unwrap();
        assert_eq!(instances_of(&case, "task_rr").len(), 2);
        assert_eq!(state_of(&case, "stage_s"), PlanItemState::Completed);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, CaseEvent::CaseCompleted { .. }))
        );
    }

    #[test]
    fn exit_termination_does_not_repeat() {
        // Table 8.8: only `complete` and `terminate` re-evaluate repetition;
        // the `exit` row does not.
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_x", "listener_l"], false),
                with_control(
                    task_with_exit("task_x", &[criterion("crit_exit", "sentry_l")]),
                    control_with(Some(rule_always()), Some(rule_feel("false")), None),
                ),
                user_listener("listener_l"),
            ],
            vec![sentry(
                "sentry_l",
                vec![on_item("listener_l", PlanItemTransition::Occur)],
                None,
            )],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "task_x"), PlanItemState::Active);

        act(
            &engine,
            &mut case,
            |c| CaseAction::UserEvent(id_of(c, "listener_l")),
            t(1),
        )
        .unwrap();
        assert_eq!(state_of(&case, "task_x"), PlanItemState::Terminated);
        assert_eq!(instances_of(&case, "task_x").len(), 1);
    }

    #[test]
    fn successor_creation_emits_create_observable_for_on_parts() {
        let engine = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_a", "task_b"], false),
                with_control(
                    task("task_a", &[]),
                    control_with(Some(rule_always()), None, None),
                ),
                task("task_b", &[criterion("crit_b", "sentry_created")]),
            ],
            vec![sentry(
                "sentry_created",
                vec![on_item("task_a", PlanItemTransition::Create)],
                None,
            )],
            vec![],
        ))
        .unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        assert_eq!(state_of(&case, "task_b"), PlanItemState::Available);

        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_a")),
            t(1),
        )
        .unwrap();
        let events = act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_a")),
            t(2),
        )
        .unwrap();
        // The successor's `create` is observable: task_b's entry fires.
        assert!(events.iter().any(|event| matches!(event,
            CaseEvent::PlanItemCreated { definition, .. } if *definition == pid("task_a"))));
        assert!(sentry_satisfied(&events, "sentry_created", "task_b"));
        assert_eq!(state_of(&case, "task_b"), PlanItemState::Enabled);
    }

    #[test]
    fn construction_rejects_invalid_feel_in_rule_condition() {
        let condition: Expression =
            serde_json::from_value(json!({ "language": "Feel", "source": "count(reviews) >" }))
                .unwrap();
        let error = CaseEngine::new(definition(
            false,
            vec![
                root(&["task_r"], false),
                with_control(
                    task("task_r", &[]),
                    control_with(
                        Some(Rule {
                            condition: Some(condition),
                        }),
                        None,
                        None,
                    ),
                ),
            ],
            vec![],
            vec![cfi_item("reviews")],
        ))
        .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Expression(ExpressionError::Parse { .. })
        ));
    }

    // ------------------------------------------------------------------
    // Discretionary planning (§8.7)
    // ------------------------------------------------------------------

    fn discretionary_item(id: &str, definition: &str) -> cmmn_core::definition::DiscretionaryItem {
        cmmn_core::definition::DiscretionaryItem {
            id: cmmn_core::ids::DiscretionaryItemId::new(id),
            name: id.to_owned(),
            definition_ref: pid(definition),
            authorized_roles: Vec::new(),
            applicability_rules: Vec::new(),
        }
    }

    fn planning_table(
        id: &str,
        context: PlanItemDefinitionId,
        items: &[&str],
    ) -> cmmn_core::definition::PlanningTable {
        cmmn_core::definition::PlanningTable {
            id: cmmn_core::ids::PlanningTableId::new(id),
            name: id.to_owned(),
            context: cmmn_core::definition::PlanningTableContext::Stage(context),
            items: items
                .iter()
                .map(|item| cmmn_core::ids::DiscretionaryItemId::new(*item))
                .collect(),
            applicability_rules: Vec::new(),
            authorized_roles: Vec::new(),
        }
    }

    fn applicability_rule(
        id: &str,
        condition: Option<&str>,
    ) -> cmmn_core::definition::ApplicabilityRule {
        cmmn_core::definition::ApplicabilityRule {
            id: cmmn_core::ids::ApplicabilityRuleId::new(id),
            name: id.to_owned(),
            condition: condition
                .map(|source| Expression::parse(ExpressionLanguage::Feel, source).unwrap()),
        }
    }

    /// A definition whose root stage owns a planning table offering the
    /// discretionary `plan_me` task (a definition NOT in any stage's
    /// children, so it starts uninstantiated).
    fn planning_definition(case_file: Vec<CaseFileItemDefinition>) -> CaseDefinition {
        let mut def = definition(
            false,
            vec![
                root(&["task_gate"], false),
                task("task_gate", &[]),
                task("plan_me", &[]),
            ],
            vec![],
            case_file,
        );
        def.plan_model.discretionary_items.insert(
            cmmn_core::ids::DiscretionaryItemId::new("disc_plan_me"),
            discretionary_item("disc_plan_me", "plan_me"),
        );
        def.plan_model.planning_tables.insert(
            cmmn_core::ids::PlanningTableId::new("pt_root"),
            planning_table("pt_root", pid("root"), &["disc_plan_me"]),
        );
        def
    }

    #[test]
    fn planning_options_offer_items_of_active_stage_tables() {
        let engine = CaseEngine::new(planning_definition(vec![])).unwrap();
        let (case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        let options = engine.planning_options(&case).unwrap();
        assert_eq!(options.len(), 1);
        assert_eq!(
            options[0].item.to_string(),
            "disc_plan_me",
            "the root stage instance is Active and owns the table"
        );
        assert_eq!(options[0].definition.to_string(), "plan_me");
        assert_eq!(options[0].table.to_string(), "pt_root");
        // The discretionary definition is not instantiated at case start.
        assert!(CaseEngine::find_instance(&case, &pid("plan_me")).is_none());
    }

    #[test]
    fn plan_instantiates_the_definition_under_the_active_stage() {
        let engine = CaseEngine::new(planning_definition(vec![])).unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        let events = plan_into(&engine, &mut case, "disc_plan_me", "root", t(1)).unwrap();
        assert!(events.iter().any(|event| matches!(
            event,
            CaseEvent::DiscretionaryItemPlanned { item, definition, .. }
                if *item == cmmn_core::ids::DiscretionaryItemId::new("disc_plan_me")
                    && *definition == pid("plan_me")
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            CaseEvent::PlanItemCreated { definition, .. } if *definition == pid("plan_me")
        )));
        // The planned occurrence follows the entry decision: no entry
        // criteria, MAR default TRUE → `enable`.
        assert_eq!(state_of(&case, "plan_me"), PlanItemState::Enabled);
        // It is a normal child of the root stage now.
        assert_eq!(
            case.plan_item(&id_of(&case, "plan_me")).unwrap().parent,
            Some(id_of(&case, "root"))
        );
    }

    #[test]
    fn plan_is_rejected_without_an_active_case() {
        let engine = CaseEngine::new(planning_definition(vec![])).unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        engine
            .apply(&mut case, CaseAction::SuspendCase, t(1))
            .unwrap();
        let error = plan_into(&engine, &mut case, "disc_plan_me", "root", t(2)).unwrap_err();
        assert!(matches!(
            error,
            EngineError::CaseNotActive(CaseState::Suspended)
        ));
    }

    #[test]
    fn plan_is_rejected_for_unknown_item_and_unknown_context() {
        let engine = CaseEngine::new(planning_definition(vec![])).unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        let unknown_item = plan_into(&engine, &mut case, "ghost", "root", t(1)).unwrap_err();
        assert!(matches!(
            unknown_item,
            EngineError::Planning(PlanningError::UnknownDiscretionaryItem { ref item_id })
                if item_id == "ghost"
        ));
        let unknown_context = engine
            .apply(
                &mut case,
                CaseAction::Plan {
                    item: cmmn_core::ids::DiscretionaryItemId::new("disc_plan_me"),
                    context: PlanItemInstanceId::new("ghost"),
                },
                t(2),
            )
            .unwrap_err();
        assert!(matches!(
            unknown_context,
            EngineError::Planning(PlanningError::UnknownContext { ref context_id })
                if context_id == "ghost"
        ));
    }

    #[test]
    fn applicability_rule_gates_planning_options_and_the_plan_action() {
        let case_file = vec![cfi_item("flag")];
        let mut def = planning_definition(case_file);
        def.plan_model.applicability_rules.insert(
            cmmn_core::ids::ApplicabilityRuleId::new("rule_flag"),
            applicability_rule("rule_flag", Some("flag.allow = true")),
        );
        // Apply the rule at the item level.
        def.plan_model
            .discretionary_items
            .get_mut(&cmmn_core::ids::DiscretionaryItemId::new("disc_plan_me"))
            .unwrap()
            .applicability_rules
            .push(cmmn_core::ids::ApplicabilityRuleId::new("rule_flag"));
        let engine = CaseEngine::new(def).unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        // The rule does not hold yet → nothing is offered.
        assert!(engine.planning_options(&case).unwrap().is_empty());
        let error = plan_into(&engine, &mut case, "disc_plan_me", "root", t(1)).unwrap_err();
        assert!(matches!(
            error,
            EngineError::Planning(PlanningError::ItemNotApplicable { ref item_id })
                if item_id == "disc_plan_me"
        ));
        // Rule satisfied → the item is offered and can be planned.
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(
                    CaseFileItemId::new("flag"),
                    Some(json!({ "allow": true })),
                ),
                t(2),
            )
            .unwrap();
        assert_eq!(engine.planning_options(&case).unwrap().len(), 1);
        plan_into(&engine, &mut case, "disc_plan_me", "root", t(3)).unwrap();
        assert_eq!(state_of(&case, "plan_me"), PlanItemState::Enabled);
    }

    #[test]
    fn planning_into_a_user_task_context_lands_in_the_parent_stage() {
        let mut def = definition(
            false,
            vec![
                root(&["task_host"], false),
                task("task_host", &[]),
                task("plan_me", &[]),
            ],
            vec![],
            vec![],
        );
        def.plan_model.discretionary_items.insert(
            cmmn_core::ids::DiscretionaryItemId::new("disc_plan_me"),
            discretionary_item("disc_plan_me", "plan_me"),
        );
        def.plan_model.planning_tables.insert(
            cmmn_core::ids::PlanningTableId::new("pt_host"),
            cmmn_core::definition::PlanningTable {
                id: cmmn_core::ids::PlanningTableId::new("pt_host"),
                name: "pt_host".to_owned(),
                context: cmmn_core::definition::PlanningTableContext::HumanTask(pid("task_host")),
                items: vec![cmmn_core::ids::DiscretionaryItemId::new("disc_plan_me")],
                applicability_rules: Vec::new(),
                authorized_roles: Vec::new(),
            },
        );
        let engine = CaseEngine::new(def).unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        // The host task must be Active before its table is usable.
        assert!(engine.planning_options(&case).unwrap().is_empty());
        let host = id_of(&case, "task_host");
        engine
            .apply(&mut case, CaseAction::Start(host), t(1))
            .unwrap();
        let options = engine.planning_options(&case).unwrap();
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].context, id_of(&case, "task_host"));
        plan_into(&engine, &mut case, "disc_plan_me", "task_host", t(2)).unwrap();
        // The planned occurrence lands in the ROOT stage, not under the task.
        assert_eq!(
            case.plan_item(&id_of(&case, "plan_me")).unwrap().parent,
            Some(id_of(&case, "root"))
        );
    }

    #[test]
    fn planned_item_blocks_case_completion_until_settled() {
        let mut def = definition(
            false,
            vec![
                root(&["task_gate"], false),
                task("task_gate", &[]),
                task("plan_me", &[]),
            ],
            vec![],
            vec![],
        );
        def.plan_model.discretionary_items.insert(
            cmmn_core::ids::DiscretionaryItemId::new("disc_plan_me"),
            discretionary_item("disc_plan_me", "plan_me"),
        );
        def.plan_model.planning_tables.insert(
            cmmn_core::ids::PlanningTableId::new("pt_root"),
            planning_table("pt_root", pid("root"), &["disc_plan_me"]),
        );
        let engine = CaseEngine::new(def).unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "task_gate")),
            t(1),
        )
        .unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "task_gate")),
            t(2),
        )
        .unwrap();
        assert_eq!(case.state(), CaseState::Active);
        // Plan an additional discretionary task into the Active root: the
        // planned Enabled occurrence now blocks manual case completion.
        plan_into(&engine, &mut case, "disc_plan_me", "root", t(3)).unwrap();
        assert_eq!(case.state(), CaseState::Active);
        let error = engine
            .apply(&mut case, CaseAction::CompleteCase, t(4))
            .unwrap_err();
        assert!(matches!(
            error,
            EngineError::Transition(TransitionError::CaseNotCompletable { blocking })
                if blocking.contains(&id_of(&case, "plan_me").to_string())
        ));
        // Settle the planned task → the case can complete now.
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "plan_me")),
            t(5),
        )
        .unwrap();
        act(
            &engine,
            &mut case,
            |c| CaseAction::Complete(id_of(c, "plan_me")),
            t(6),
        )
        .unwrap();
        let events = engine
            .apply(&mut case, CaseAction::CompleteCase, t(7))
            .unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, CaseEvent::CaseCompleted { .. }))
        );
        assert_eq!(case.state(), CaseState::Completed);
    }

    #[test]
    fn planned_item_with_entry_criteria_waits_for_its_criterion() {
        let mut def = definition(
            false,
            vec![
                root(&["trigger_task"], false),
                task("trigger_task", &[]),
                task("plan_me", &[criterion("crit_plan", "sentry_data")]),
            ],
            vec![sentry(
                "sentry_data",
                vec![on_cfi("data", CaseFileItemTransition::Update)],
                None,
            )],
            vec![cfi_item("data")],
        );
        def.plan_model.discretionary_items.insert(
            cmmn_core::ids::DiscretionaryItemId::new("disc_plan_me"),
            discretionary_item("disc_plan_me", "plan_me"),
        );
        def.plan_model.planning_tables.insert(
            cmmn_core::ids::PlanningTableId::new("pt_root"),
            planning_table("pt_root", pid("root"), &["disc_plan_me"]),
        );
        let engine = CaseEngine::new(def).unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        // Plan before the criterion can ever fire: the instance stays
        // Available, armed for its entry sentry.
        plan_into(&engine, &mut case, "disc_plan_me", "root", t(1)).unwrap();
        assert_eq!(state_of(&case, "plan_me"), PlanItemState::Available);
        // Fire the case-file criterion → the planned item is enabled.
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileCreate(CaseFileItemId::new("data"), Some(json!("v1"))),
                t(2),
            )
            .unwrap();
        engine
            .apply(
                &mut case,
                CaseAction::CaseFileUpdate(CaseFileItemId::new("data"), Some(json!("v2"))),
                t(3),
            )
            .unwrap();
        assert_eq!(state_of(&case, "plan_me"), PlanItemState::Enabled);
    }

    #[test]
    fn fixture_discretionary_item_is_planable_once_risk_assessment_is_active() {
        let model = cmmn_json::deserialize_case_definition(FIXTURE).unwrap();
        let engine = CaseEngine::new(model).unwrap();
        let (mut case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
        // risk_assessment is not active yet → no planning options at all
        // (its stage instance is dormant).
        assert!(engine.planning_options(&case).unwrap().is_empty());
        // The discretionary definition was not instantiated at case start.
        assert!(CaseEngine::find_instance(&case, &pid("legal_review")).is_none());
        // Drive risk_assessment to Active: start the verify stage and
        // complete both verify tasks → kyc_complete occurs → the stage is
        // enabled; then start it.
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "verify")),
            t(1),
        )
        .unwrap();
        for name in ["verify_identity", "check_documents"] {
            act(
                &engine,
                &mut case,
                |c| CaseAction::Start(id_of(c, name)),
                t(2),
            )
            .unwrap();
            act(
                &engine,
                &mut case,
                |c| CaseAction::Complete(id_of(c, name)),
                t(3),
            )
            .unwrap();
        }
        assert_eq!(state_of(&case, "risk_assessment"), PlanItemState::Enabled);
        act(
            &engine,
            &mut case,
            |c| CaseAction::Start(id_of(c, "risk_assessment")),
            t(4),
        )
        .unwrap();
        assert_eq!(state_of(&case, "risk_assessment"), PlanItemState::Active);
        let options = engine.planning_options(&case).unwrap();
        assert_eq!(options.len(), 1);
        assert_eq!(options[0].item.to_string(), "discretionary_legal_review");
        assert_eq!(options[0].definition.to_string(), "legal_review");
        // Plan it: the legal_review task becomes Enabled under risk_assessment.
        let risk_assessment = id_of(&case, "risk_assessment");
        engine
            .apply(
                &mut case,
                CaseAction::Plan {
                    item: cmmn_core::ids::DiscretionaryItemId::new("discretionary_legal_review"),
                    context: risk_assessment,
                },
                t(5),
            )
            .unwrap();
        let legal = id_of(&case, "legal_review");
        assert_eq!(
            case.plan_item(&legal).unwrap().state(),
            PlanItemState::Enabled
        );
        // Settle it so the scenario stays completable.
        engine
            .apply(&mut case, CaseAction::Start(legal.clone()), t(6))
            .unwrap();
        engine
            .apply(&mut case, CaseAction::Complete(legal), t(7))
            .unwrap();
        assert_eq!(
            case.plan_item(&id_of(&case, "legal_review"))
                .unwrap()
                .state(),
            PlanItemState::Completed
        );
    }
}
