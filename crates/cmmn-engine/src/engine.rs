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

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use cmmn_core::definition::{CaseDefinition, CaseFileItemTransition, OnPart, PlanItemKind, Rule};
use cmmn_core::event::CaseEvent;
use cmmn_core::expression::Expression;
use cmmn_core::ids::{CaseId, PlanItemDefinitionId, PlanItemInstanceId, SentryId};
use cmmn_core::runtime::{
    CaseInstance, CaseState, CaseTransition, PlanItemEvent, PlanItemKindClass, PlanItemState,
    TransitionError,
};
use indexmap::IndexMap;

use crate::action::CaseAction;
use crate::error::EngineError;
use crate::run_state::{OnPartIndex, OnPartKey, RunState};
use crate::scope::evaluate_expression;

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
                let parsed = Expression::parse(if_part.language, if_part.source.clone())?;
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
                    Expression::parse(condition.language, condition.source.clone())?;
                }
            }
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
        })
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
    /// start events, and runs the quiescence loop.
    pub fn start(
        &self,
        case_id: CaseId,
        at: DateTime<Utc>,
    ) -> Result<(CaseInstance, Vec<CaseEvent>), EngineError> {
        let mut case = CaseInstance::start(&self.model, case_id, at);
        let mut events: Vec<CaseEvent> = case
            .history()
            .iter()
            .map(|record| record.event.clone())
            .collect();
        let mut terminal = Vec::new();
        self.run_to_quiescence(&mut case, at, &mut events, &mut terminal)?;
        Ok((case, events))
    }

    /// Applies `action` to `case` and returns every emitted
    /// [`CaseEvent`] (action events first, then consequential events in
    /// emission order).
    ///
    /// Plan item work and the suspend/terminate/complete case transitions
    /// require an active case ([`EngineError::CaseNotActive`]); case file
    /// work is allowed in any non-closed case state and `resume` in any
    /// state the core transition table accepts. `CompleteCase` additionally
    /// rejects completion while required items are unsettled
    /// ([`TransitionError::CaseNotCompletable`], §8.6.3).
    pub fn apply(
        &self,
        case: &mut CaseInstance,
        action: CaseAction,
        at: DateTime<Utc>,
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
            CaseAction::UserEvent(id) => self.dispatch_item(
                case,
                &id,
                PlanItemEvent::Occur,
                at,
                &mut events,
                &mut terminal,
            )?,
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
        self.run_to_quiescence(case, at, &mut events, &mut terminal)?;
        Ok(events)
    }

    /// The quiescence loop: replays the history into [`RunState`], then
    /// passes over sentry evaluation, stage-child activation, repetition
    /// successors, nested-stage auto-completion, and case auto-completion
    /// until nothing fires.
    fn run_to_quiescence(
        &self,
        case: &mut CaseInstance,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
        terminal: &mut Vec<PlanItemInstanceId>,
    ) -> Result<(), EngineError> {
        let mut run = RunState::replay(&self.model.plan_model, case.history(), &self.on_part_index);
        for _iteration in 0..=QUIESCENCE_LIMIT {
            if case.state() != CaseState::Active {
                return Ok(());
            }
            let progressed = self.evaluate_sentries(case, &mut run, at, events)?
                | self.activate_stage_children(case, &mut run, at, events)?
                | self.create_repetition_successors(case, &mut run, at, events, terminal)?
                | self.auto_complete_stages(case, &mut run, at, events, terminal)?
                | self.auto_complete_case(case, &mut run, at, events)?;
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
    /// `exit`. If-parts evaluate against the current case file; a FALSE
    /// result leaves the accumulation intact for re-evaluation on later
    /// passes (spec-notes §8.2.1 default).
    fn evaluate_sentries(
        &self,
        case: &mut CaseInstance,
        run: &mut RunState,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) -> Result<bool, EngineError> {
        let mut progressed = false;
        loop {
            let mut fired = false;
            for (sentry_id, sentry) in &self.model.plan_model.sentries {
                if !run.is_satisfied(sentry_id) {
                    continue;
                }
                if sentry.on_parts.is_empty() && !run.case_file_seen() {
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
                    let fires = match self.if_parts.get(sentry_id) {
                        Some(expression) => evaluate_expression(&self.model, case, expression)?,
                        None => true,
                    };
                    if !fires {
                        continue;
                    }
                    run.consume(&criterion.owner, sentry_id);
                    let satisfied = CaseEvent::SentrySatisfied {
                        case_id: case.id.clone(),
                        sentry: sentry_id.clone(),
                        plan_item: criterion.owner.clone(),
                    };
                    events.push(satisfied.clone());
                    case.history.push(cmmn_core::event::CaseEventRecord {
                        sequence: case.history.len() as u64,
                        timestamp: at,
                        event: satisfied,
                    });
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
    /// criterion = TRUE; the ManualActivationRule then picks `enable` vs
    /// `start`, §8.6.2) to the dormant Stage/Task children of every Active
    /// stage instance — including the root case plan (whose children are
    /// activated on the first pass of `start`) and repetition successors
    /// created during this apply. Deeper stages activate when they
    /// themselves are started.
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
                let unconditional = self
                    .model
                    .plan_model
                    .plan_items
                    .get(child_definition)
                    .is_some_and(|definition| definition.entry_criteria.is_empty());
                if !unconditional
                    || self.kind_classes.get(child_definition).copied()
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
                    let event = self.entry_decision(case, child_definition)?;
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
            let (_successor, created) =
                case.create_plan_item_instance(&self.model, &definition_id, &parent, at)?;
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
}
