//! End-to-end: the trust-onboarding fixture walked through its full
//! adaptive scenario via the event-driven engine.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use chrono::{DateTime, TimeZone, Utc};
use cmmn_core::definition::CaseFileItemTransition;
use cmmn_core::event::CaseEvent;
use cmmn_core::ids::{CaseFileItemId, CaseId, PlanItemDefinitionId, PlanItemInstanceId, SentryId};
use cmmn_core::runtime::{CaseInstance, CaseState, PlanItemState, TransitionError};
use cmmn_engine::{CaseAction, CaseEngine, EngineError};
use serde_json::json;

const FIXTURE: &str = include_str!("../../cmmn-json/fixtures/trust-onboarding.case.json");

fn engine() -> CaseEngine {
    CaseEngine::new(cmmn_json::deserialize_case_definition(FIXTURE).unwrap()).unwrap()
}

fn t(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 5, 14, minute, 0).unwrap()
}

fn stamp(tick: &mut u32) -> DateTime<Utc> {
    *tick += 1;
    t(*tick)
}

fn def(name: &str) -> PlanItemDefinitionId {
    PlanItemDefinitionId::new(name)
}

fn id_of(case: &CaseInstance, name: &str) -> PlanItemInstanceId {
    CaseEngine::find_instance(case, &def(name)).unwrap()
}

fn state_of(case: &CaseInstance, name: &str) -> PlanItemState {
    case.plan_item(&id_of(case, name)).unwrap().state()
}

fn start_and_complete(
    engine: &CaseEngine,
    case: &mut CaseInstance,
    name: &str,
    tick: &mut u32,
) -> Vec<CaseEvent> {
    let id = id_of(case, name);
    engine
        .apply(case, CaseAction::Start(id), stamp(tick))
        .unwrap();
    let id = id_of(case, name);
    engine
        .apply(case, CaseAction::Complete(id), stamp(tick))
        .unwrap()
}

fn act(
    engine: &CaseEngine,
    case: &mut CaseInstance,
    action: impl FnOnce(&CaseInstance) -> CaseAction,
    tick: &mut u32,
) -> Result<Vec<CaseEvent>, EngineError> {
    let action = action(case);
    engine.apply(case, action, stamp(tick))
}

fn satisfied(events: &[CaseEvent], sentry: &str, owner: &str) -> bool {
    events.iter().any(|event| {
        matches!(event,
            CaseEvent::SentrySatisfied { sentry: s, plan_item: p, .. }
                if *s == SentryId::new(sentry) && *p == def(owner))
    })
}

#[test]
fn trust_onboarding_full_adaptive_scenario() {
    let engine = engine();
    let mut tick = 0u32;

    let (mut case, start_events) = engine
        .start(CaseId::new("trust_case_1"), stamp(&mut tick))
        .unwrap();
    assert_eq!(case.state(), CaseState::Active);
    assert_eq!(
        state_of(&case, "trust_onboarding_plan"),
        PlanItemState::Active
    );
    assert_eq!(state_of(&case, "establish_trust"), PlanItemState::Enabled);
    assert_eq!(state_of(&case, "verify"), PlanItemState::Enabled);
    for name in [
        "collect_trust_deed",
        "identify_settlor",
        "identify_trustees",
        "kyc_complete",
        "risk_assessment",
        "screen_sanctions",
        "enhanced_due_diligence",
        "verification_timeout",
    ] {
        assert_eq!(state_of(&case, name), PlanItemState::Available, "{name}");
    }
    assert!(start_events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemEnabled { definition, .. }
            if *definition == def("establish_trust"))));

    act(
        &engine,
        &mut case,
        |c| CaseAction::Start(id_of(c, "establish_trust")),
        &mut tick,
    )
    .unwrap();
    assert_eq!(state_of(&case, "establish_trust"), PlanItemState::Active);
    assert_eq!(
        state_of(&case, "collect_trust_deed"),
        PlanItemState::Enabled
    );
    assert_eq!(
        state_of(&case, "identify_settlor"),
        PlanItemState::Available
    );
    assert_eq!(
        state_of(&case, "identify_trustees"),
        PlanItemState::Available
    );

    act(
        &engine,
        &mut case,
        |c| CaseAction::Start(id_of(c, "collect_trust_deed")),
        &mut tick,
    )
    .unwrap();
    act(
        &engine,
        &mut case,
        |c| CaseAction::Complete(id_of(c, "collect_trust_deed")),
        &mut tick,
    )
    .unwrap();
    assert_eq!(
        state_of(&case, "collect_trust_deed"),
        PlanItemState::Completed
    );

    let events = engine
        .apply(
            &mut case,
            CaseAction::CaseFileCreate(
                CaseFileItemId::new("trust_deed"),
                Some(json!({"deedNumber": "TD-2026-044", "executionDate": "2026-09-05"})),
            ),
            stamp(&mut tick),
        )
        .unwrap();
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::CaseFileTransition { definition, transition: CaseFileItemTransition::Create, .. }
            if *definition == CaseFileItemId::new("trust_deed"))));
    assert!(satisfied(
        &events,
        "sentry_trust_deed_created",
        "identify_settlor"
    ));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemEnabled { definition, .. }
            if *definition == def("identify_settlor"))));
    assert_eq!(state_of(&case, "identify_settlor"), PlanItemState::Enabled);
    for name in [
        "identify_trustees",
        "screen_sanctions",
        "kyc_complete",
        "enhanced_due_diligence",
    ] {
        assert_eq!(state_of(&case, name), PlanItemState::Available, "{name}");
    }

    start_and_complete(&engine, &mut case, "identify_settlor", &mut tick);
    assert_eq!(
        state_of(&case, "identify_settlor"),
        PlanItemState::Completed
    );
    assert_eq!(state_of(&case, "establish_trust"), PlanItemState::Active);

    act(
        &engine,
        &mut case,
        |_c| CaseAction::CaseFileCreate(CaseFileItemId::new("trustees"), Some(json!([]))),
        &mut tick,
    )
    .unwrap();
    let events = engine
        .apply(
            &mut case,
            CaseAction::CaseFileUpdate(CaseFileItemId::new("trustees"), Some(json!([]))),
            stamp(&mut tick),
        )
        .unwrap();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, CaseEvent::SentrySatisfied { .. }))
    );
    assert_eq!(
        state_of(&case, "identify_trustees"),
        PlanItemState::Available
    );

    let events = engine
        .apply(
            &mut case,
            CaseAction::CaseFileUpdate(
                CaseFileItemId::new("trustees"),
                Some(json!([
                    {"fullName": "Trustee One", "idNumber": "T-1"},
                    {"fullName": "Trustee Two", "idNumber": "T-2"}
                ])),
            ),
            stamp(&mut tick),
        )
        .unwrap();
    assert!(satisfied(
        &events,
        "sentry_trustees_updated",
        "identify_trustees"
    ));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemEnabled { definition, .. }
            if *definition == def("identify_trustees"))));
    assert_eq!(state_of(&case, "identify_trustees"), PlanItemState::Enabled);

    let events = start_and_complete(&engine, &mut case, "identify_trustees", &mut tick);
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemCompleted { definition, .. }
            if *definition == def("establish_trust"))));
    assert_eq!(state_of(&case, "establish_trust"), PlanItemState::Completed);

    act(
        &engine,
        &mut case,
        |c| CaseAction::Start(id_of(c, "verify")),
        &mut tick,
    )
    .unwrap();
    assert_eq!(state_of(&case, "verify"), PlanItemState::Active);
    assert_eq!(state_of(&case, "verify_identity"), PlanItemState::Enabled);
    assert_eq!(state_of(&case, "check_documents"), PlanItemState::Enabled);
    assert_eq!(
        state_of(&case, "screen_sanctions"),
        PlanItemState::Available
    );
    assert_eq!(
        state_of(&case, "verification_timeout"),
        PlanItemState::Available
    );

    start_and_complete(&engine, &mut case, "verify_identity", &mut tick);
    assert_eq!(state_of(&case, "kyc_complete"), PlanItemState::Available);

    let events = start_and_complete(&engine, &mut case, "check_documents", &mut tick);
    assert!(satisfied(
        &events,
        "sentry_verify_tasks_completed",
        "kyc_complete"
    ));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemOccurred { definition, .. }
            if *definition == def("kyc_complete"))));
    assert!(satisfied(
        &events,
        "sentry_kyc_occurred",
        "screen_sanctions"
    ));
    assert!(satisfied(&events, "sentry_kyc_occurred", "risk_assessment"));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemEnabled { definition, .. } if *definition == def("screen_sanctions"))));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemEnabled { definition, .. } if *definition == def("risk_assessment"))));
    assert_eq!(state_of(&case, "kyc_complete"), PlanItemState::Completed);
    assert_eq!(state_of(&case, "screen_sanctions"), PlanItemState::Enabled);
    assert_eq!(state_of(&case, "risk_assessment"), PlanItemState::Enabled);

    act(
        &engine,
        &mut case,
        |_c| CaseAction::CaseFileCreate(CaseFileItemId::new("beneficiaries"), Some(json!([]))),
        &mut tick,
    )
    .unwrap();
    let events = engine
        .apply(
            &mut case,
            CaseAction::CaseFileUpdate(
                CaseFileItemId::new("beneficiaries"),
                Some(json!([
                    {"fullName": "Beneficiary One", "share": 0.6},
                    {"fullName": "Beneficiary Two", "share": 0.4}
                ])),
            ),
            stamp(&mut tick),
        )
        .unwrap();
    assert!(satisfied(
        &events,
        "sentry_beneficiaries_updated",
        "enhanced_due_diligence"
    ));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemEnabled { definition, .. }
            if *definition == def("enhanced_due_diligence"))));
    assert_eq!(
        state_of(&case, "enhanced_due_diligence"),
        PlanItemState::Enabled
    );

    act(
        &engine,
        &mut case,
        |c| CaseAction::Start(id_of(c, "risk_assessment")),
        &mut tick,
    )
    .unwrap();
    assert_eq!(state_of(&case, "risk_assessment"), PlanItemState::Active);

    // The compliance officer plans an ad-hoc legal counsel review into the
    // now-active risk assessment stage (discretionary item from its planning
    // table, §8.7). The definition was not instantiated at case start.
    assert!(matches!(
        CaseEngine::find_instance(&case, &def("legal_review")),
        None
    ));
    let options = engine.planning_options(&case).unwrap();
    assert_eq!(options.len(), 1);
    assert_eq!(options[0].item.to_string(), "discretionary_legal_review");
    assert_eq!(options[0].definition.to_string(), "legal_review");
    let risk = id_of(&case, "risk_assessment");
    let events = engine
        .apply(
            &mut case,
            CaseAction::Plan {
                item: cmmn_core::ids::DiscretionaryItemId::new("discretionary_legal_review"),
                context: risk,
            },
            stamp(&mut tick),
        )
        .unwrap();
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::DiscretionaryItemPlanned { definition, .. }
            if *definition == def("legal_review"))));
    assert_eq!(state_of(&case, "legal_review"), PlanItemState::Enabled);
    start_and_complete(&engine, &mut case, "legal_review", &mut tick);
    assert_eq!(state_of(&case, "legal_review"), PlanItemState::Completed);

    let events = start_and_complete(&engine, &mut case, "screen_sanctions", &mut tick);
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemCompleted { definition, .. } if *definition == def("verify"))));
    assert_eq!(state_of(&case, "verify"), PlanItemState::Completed);
    assert_eq!(case.state(), CaseState::Active);

    let events = start_and_complete(&engine, &mut case, "enhanced_due_diligence", &mut tick);
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemCompleted { definition, .. }
            if *definition == def("risk_assessment"))));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, CaseEvent::CasePlanCompleted { .. }))
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, CaseEvent::CaseCompleted { .. }))
    );
    assert_eq!(case.state(), CaseState::Completed);
    assert!(case.completed_at.is_some());

    let history = case.history();
    let satisfied_total = history
        .iter()
        .filter(|record| matches!(record.event, CaseEvent::SentrySatisfied { .. }))
        .count();
    assert_eq!(satisfied_total, 6);
    assert!(history.iter().any(|record| matches!(&record.event,
        CaseEvent::PlanItemOccurred { definition, .. } if *definition == def("kyc_complete"))));
    for pair in history.windows(2) {
        assert!(pair[0].sequence < pair[1].sequence);
        assert!(pair[0].timestamp <= pair[1].timestamp);
    }
}

#[test]
fn error_paths_unknown_instances_and_inactive_case() {
    let engine = engine();
    let mut tick = 0u32;
    let (mut case, _) = engine
        .start(CaseId::new("trust_case_err"), stamp(&mut tick))
        .unwrap();

    let error = engine
        .apply(
            &mut case,
            CaseAction::Start(PlanItemInstanceId::new("ghost")),
            stamp(&mut tick),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        EngineError::Transition(TransitionError::UnknownInstance { ref id }) if id == "ghost"
    ));

    let error = engine
        .apply(
            &mut case,
            CaseAction::CaseFileUpdate(CaseFileItemId::new("ghost_cfi"), Some(json!(1))),
            stamp(&mut tick),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        EngineError::Transition(TransitionError::UnknownInstance { ref id }) if id == "ghost_cfi"
    ));

    engine
        .apply(&mut case, CaseAction::TerminateCase, stamp(&mut tick))
        .unwrap();
    assert_eq!(case.state(), CaseState::Terminated);
    let error = act(
        &engine,
        &mut case,
        |c| CaseAction::Enable(id_of(c, "collect_trust_deed")),
        &mut tick,
    )
    .unwrap_err();
    assert!(matches!(
        error,
        EngineError::CaseNotActive(CaseState::Terminated)
    ));
}

#[test]
fn verification_timeout_timer_exits_an_active_verify_task() {
    let engine = engine();
    let mut tick = 0u32;
    let (mut case, _) = engine
        .start(CaseId::new("trust_case_timeout"), stamp(&mut tick))
        .unwrap();

    // The timer listener is a child of the `verify` stage: per the M2c
    // arming rule (DESIGN.md) its clock starts when the stage becomes
    // Active, so it is not armed while `verify` is dormant.
    assert_eq!(
        state_of(&case, "verification_timeout"),
        PlanItemState::Available
    );
    assert!(engine.timer_deadlines(&case).is_empty());

    // Start the verify stage; the PT72H timeout clock starts now.
    let verify_at = stamp(&mut tick);
    let verify = id_of(&case, "verify");
    engine
        .apply(&mut case, CaseAction::Start(verify), verify_at)
        .unwrap();
    assert_eq!(state_of(&case, "verify"), PlanItemState::Active);
    let timeout = id_of(&case, "verification_timeout");
    let deadline = verify_at + chrono::Duration::hours(72);
    assert_eq!(
        engine.timer_deadlines(&case),
        vec![(timeout.clone(), deadline)]
    );
    assert!(
        engine
            .due_timers(&case, deadline - chrono::Duration::hours(1))
            .is_empty()
    );
    assert_eq!(engine.due_timers(&case, deadline).len(), 1);

    // Start an identity verification task so the exit criterion is armed.
    let verify_identity = id_of(&case, "verify_identity");
    engine
        .apply(
            &mut case,
            CaseAction::Start(verify_identity),
            stamp(&mut tick),
        )
        .unwrap();
    assert_eq!(state_of(&case, "verify_identity"), PlanItemState::Active);

    // Firing before the deadline is rejected by the caller-driven engine.
    let error = engine
        .apply(
            &mut case,
            CaseAction::TimerFired(timeout.clone()),
            deadline - chrono::Duration::hours(1),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        EngineError::Timer(cmmn_engine::error::TimerError::NotDue { .. })
    ));

    // At the deadline the timer elapses: the timeout listener completes and
    // its occurrence exits the active verify task via the
    // `sentry_verification_timed_out` exit criterion.
    let events = engine
        .apply(&mut case, CaseAction::TimerFired(timeout), deadline)
        .unwrap();
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemOccurred { definition, .. }
            if *definition == def("verification_timeout"))));
    assert!(satisfied(
        &events,
        "sentry_verification_timed_out",
        "verify_identity"
    ));
    assert!(events.iter().any(|event| matches!(event,
        CaseEvent::PlanItemTerminated { definition, .. }
            if *definition == def("verify_identity"))));
    assert_eq!(
        state_of(&case, "verification_timeout"),
        PlanItemState::Completed
    );
    assert_eq!(
        state_of(&case, "verify_identity"),
        PlanItemState::Terminated
    );
    // The remaining work of the stage is untouched.
    assert_eq!(state_of(&case, "check_documents"), PlanItemState::Enabled);
    assert_eq!(state_of(&case, "verify"), PlanItemState::Active);
    assert_eq!(case.state(), CaseState::Active);
    // The completed listener is no longer armed.
    assert!(engine.timer_deadlines(&case).is_empty());
}
