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

use chrono::{DateTime, Utc};
use cmmn_core::definition::{CaseDefinition, CaseFileItemTransition, OnPart, PlanItemKind};
use cmmn_core::event::CaseEvent;
use cmmn_core::expression::Expression;
use cmmn_core::ids::{CaseId, PlanItemDefinitionId, PlanItemInstanceId, SentryId};
use cmmn_core::runtime::{
    CaseInstance, CaseState, CaseTransition, PlanItemEvent, PlanItemInstance, PlanItemKindClass,
    PlanItemState,
};
use indexmap::IndexMap;

use crate::action::CaseAction;
use crate::error::EngineError;
use crate::run_state::{OnPartIndex, OnPartKey, RunState};
use crate::scope::evaluate_if_part;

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
    /// Validates the model, eagerly parses every sentry if-part (invalid FEEL
    /// is a construction error), and builds the on-part and criterion
    /// reverse indexes.
    pub fn new(model: CaseDefinition) -> Result<Self, EngineError> {
        model.validate()?;
        let mut if_parts = IndexMap::new();
        for sentry in model.plan_model.sentries.values() {
            if let Some(if_part) = &sentry.if_part {
                let parsed = Expression::parse(if_part.language, if_part.source.clone())?;
                if_parts.insert(sentry.id.clone(), parsed);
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
        self.run_to_quiescence(&mut case, at, &mut events)?;
        Ok((case, events))
    }

    /// Applies `action` to `case` and returns every emitted
    /// [`CaseEvent`] (action events first, then consequential events in
    /// emission order).
    ///
    /// Plan item work and the suspend/terminate/complete case transitions
    /// require an active case ([`EngineError::CaseNotActive`]); case file
    /// work is allowed in any non-closed case state and `resume` in any
    /// state the core transition table accepts.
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
        match action {
            CaseAction::Enable(id) => {
                self.dispatch_item(case, &id, PlanItemEvent::Enable, at, &mut events)?
            }
            CaseAction::Start(id) => {
                self.require_active(case)?;
                let event = match case.plan_item(&id).map(|item| item.state()) {
                    Some(PlanItemState::Available) => PlanItemEvent::Start,
                    _ => PlanItemEvent::ManualStart,
                };
                let emitted = case.dispatch_plan_item_event(&id, event, at)?;
                events.extend(emitted);
            }
            CaseAction::Complete(id) => {
                self.dispatch_item(case, &id, PlanItemEvent::Complete, at, &mut events)?
            }
            CaseAction::Suspend(id) => {
                self.dispatch_item(case, &id, PlanItemEvent::Suspend, at, &mut events)?
            }
            CaseAction::Resume(id) => {
                self.dispatch_item(case, &id, PlanItemEvent::Resume, at, &mut events)?
            }
            CaseAction::Terminate(id) => {
                self.dispatch_item(case, &id, PlanItemEvent::Terminate, at, &mut events)?
            }
            CaseAction::Disable(id) => {
                self.dispatch_item(case, &id, PlanItemEvent::Disable, at, &mut events)?
            }
            CaseAction::ReEnable(id) => {
                self.dispatch_item(case, &id, PlanItemEvent::Reenable, at, &mut events)?
            }
            CaseAction::Fault(id) => {
                self.dispatch_item(case, &id, PlanItemEvent::Fault, at, &mut events)?
            }
            CaseAction::UserEvent(id) => {
                self.dispatch_item(case, &id, PlanItemEvent::Occur, at, &mut events)?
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
                let emitted = case.transition(CaseTransition::Complete, at)?;
                events.extend(emitted);
            }
        }
        self.run_to_quiescence(case, at, &mut events)?;
        Ok(events)
    }

    /// The quiescence loop: replays the history into [`RunState`], then
    /// passes over sentry evaluation, stage-child activation, nested-stage
    /// auto-completion, and case auto-completion until nothing fires.
    fn run_to_quiescence(
        &self,
        case: &mut CaseInstance,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) -> Result<(), EngineError> {
        let mut run = RunState::replay(&self.model.plan_model, case.history(), &self.on_part_index);
        let mut activated: HashSet<PlanItemInstanceId> = HashSet::new();
        for _iteration in 0..=QUIESCENCE_LIMIT {
            if case.state() != CaseState::Active {
                return Ok(());
            }
            let progressed = self.evaluate_sentries(case, &mut run, at, events)?
                | self.activate_started_stages(case, &mut run, at, events, &mut activated)?
                | self.auto_complete_stages(case, &mut run, at, events)?
                | self.auto_complete_case(case, &mut run, at, events)?;
            if !progressed {
                return Ok(());
            }
        }
        Err(EngineError::DidNotQuiesce(QUIESCENCE_LIMIT))
    }

    /// Evaluates all fully accumulated, unconsumed, armed criteria until a
    /// full scan produces no firing.
    ///
    /// Firing emits [`CaseEvent::SentrySatisfied`] (one per criterion) and
    /// dispatches the criterion's effect: `enable` for entry criteria on
    /// Stage/Task (manual activation defaults to TRUE — no MAR model in M1),
    /// `occur` for entry criteria on Milestone/EventListener, and `exit` for
    /// exit criteria. If-parts evaluate against the current case file; a
    /// FALSE result leaves the accumulation intact for re-evaluation on
    /// later passes (spec-notes §8.2.1 default).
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
                    let Some(instance_id) = Self::find_instance(case, &criterion.owner) else {
                        continue;
                    };
                    let armed = match case.plan_item(&instance_id) {
                        Some(instance) => is_armed(instance, criterion.is_exit),
                        None => false,
                    };
                    if !armed {
                        continue;
                    }
                    let fires = match self.if_parts.get(sentry_id) {
                        Some(expression) => evaluate_if_part(&self.model, case, expression)?,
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
                        (false, Some(PlanItemKindClass::StageTask)) => PlanItemEvent::Enable,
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
    /// criterion = TRUE, MAR default TRUE → `enable`) to the unconditional
    /// Stage/Task children of every stage instance started during this
    /// apply; deeper stages activate when they themselves are started.
    fn activate_started_stages(
        &self,
        case: &mut CaseInstance,
        run: &mut RunState,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
        activated: &mut HashSet<PlanItemInstanceId>,
    ) -> Result<bool, EngineError> {
        let mut progressed = false;
        let started: Vec<PlanItemInstanceId> = events
            .iter()
            .filter_map(|event| match event {
                CaseEvent::PlanItemStarted { item, .. } => Some(item.clone()),
                _ => None,
            })
            .filter(|item| activated.insert(item.clone()))
            .collect();
        for stage_instance in started {
            let Some(instance) = case.plan_item(&stage_instance) else {
                continue;
            };
            if instance.state() != PlanItemState::Active {
                continue;
            }
            let Some(info) = self.stages.get(&instance.definition_id) else {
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
                let Some(child_id) = Self::find_instance(case, child_definition) else {
                    continue;
                };
                let dormant = case
                    .plan_item(&child_id)
                    .is_some_and(|child| child.state() == PlanItemState::Available);
                if !dormant {
                    continue;
                }
                let emitted =
                    case.dispatch_plan_item_event(&child_id, PlanItemEvent::Enable, at)?;
                run.observe_all(&emitted, &self.on_part_index);
                events.extend(emitted);
                progressed = true;
            }
        }
        Ok(progressed)
    }

    /// Auto-completes active nested stages (Table 8.12): with
    /// `auto_complete = true` when no child is `Active`/`Enabled`/`Suspended`
    /// (dormant `Available` children are abandoned); with
    /// `auto_complete = false` when all children are settled. The root stage
    /// is excluded — the case completes through [`Self::auto_complete_case`].
    fn auto_complete_stages(
        &self,
        case: &mut CaseInstance,
        run: &mut RunState,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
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
                let done = |child_states: &[PlanItemState]| {
                    if info.auto_complete {
                        child_states.iter().all(|state| {
                            !matches!(
                                state,
                                PlanItemState::Active
                                    | PlanItemState::Enabled
                                    | PlanItemState::Suspended
                            )
                        })
                    } else {
                        !child_states.is_empty()
                            && child_states.iter().all(|state| state.is_settled())
                    }
                };
                let child_states: Vec<PlanItemState> = children
                    .iter()
                    .filter_map(|child| case.plan_item(child).map(|item| item.state()))
                    .collect();
                if child_states.len() == children.len() && done(&child_states) {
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
                progressed = true;
            }
        }
    }

    /// Auto-completes the case (Table 8.6 `complete`): when the plan model
    /// is `auto_complete` and no plan item is `Active`/`Enabled`/`Suspended`,
    /// the core `complete` transition drives the root stage and mirrors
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
        let open = case.plan_items.values().any(|item| {
            item.parent.is_some()
                && matches!(
                    item.state(),
                    PlanItemState::Active | PlanItemState::Enabled | PlanItemState::Suspended
                )
        });
        if open {
            return Ok(false);
        }
        let emitted = case.transition(CaseTransition::Complete, at)?;
        run.observe_all(&emitted, &self.on_part_index);
        events.extend(emitted);
        Ok(true)
    }

    fn dispatch_item(
        &self,
        case: &mut CaseInstance,
        id: &PlanItemInstanceId,
        event: PlanItemEvent,
        at: DateTime<Utc>,
        events: &mut Vec<CaseEvent>,
    ) -> Result<(), EngineError> {
        self.require_active(case)?;
        let emitted = case.dispatch_plan_item_event(id, event, at)?;
        events.extend(emitted);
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

/// Whether a criterion is armed for its owner: entry criteria fire only
/// while the owner is `Available`, exit criteria while it is `Active` (§8.5;
/// the root stage is `Active` exactly while the case is).
fn is_armed(instance: &PlanItemInstance, is_exit: bool) -> bool {
    if is_exit {
        instance.state() == PlanItemState::Active
    } else {
        instance.state() == PlanItemState::Available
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
        MilestoneDefinition, Multiplicity, OnPart, PlanItemDefinition, PlanItemTransition,
        PlanningMode, Sentry, StageDefinition, TaskDefinition, TaskType,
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
        }
    }

    fn milestone(id: &str, entry: &[cmmn_core::definition::Criterion]) -> PlanItemDefinition {
        PlanItemDefinition {
            id: pid(id),
            name: id.to_owned(),
            kind: PlanItemKind::Milestone(MilestoneDefinition {}),
            entry_criteria: entry.to_vec(),
            exit_criteria: Vec::new(),
        }
    }

    fn user_listener(id: &str) -> PlanItemDefinition {
        PlanItemDefinition {
            id: pid(id),
            name: id.to_owned(),
            kind: PlanItemKind::EventListener(EventListenerDefinition::User),
            entry_criteria: Vec::new(),
            exit_criteria: Vec::new(),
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
                evaluate_if_part(&engine.model, &case, &expression).unwrap(),
                "{source}"
            );
        }
        let negative = Expression::parse(ExpressionLanguage::Feel, "count(trustees) > 2").unwrap();
        assert!(!evaluate_if_part(&engine.model, &case, &negative).unwrap());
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
}
