//! Persistence layer tests: the `CaseRepository` trait contract against an
//! in-memory fake (same JSON-codec + compare-and-swap semantics as the
//! feature-gated SQLite reference implementation in `sqlite.rs`), and the
//! `CaseService` load → apply → save → notify flow.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, TimeZone, Utc};
use cmmn_core::event::CaseEventRecord;
use cmmn_core::ids::{CaseFileItemId, CaseId};
use cmmn_core::runtime::{CaseInstance, CaseState};
use cmmn_engine::{
    CaseAction, CaseEngine, CaseEventSubscriber, CaseRepository, CaseService, CaseUpdate,
    EngineError, RepoError, ServiceError,
};
use serde_json::json;

const FIXTURE: &str = include_str!("../../cmmn-json/fixtures/trust-onboarding.case.json");

fn engine() -> CaseEngine {
    CaseEngine::new(cmmn_json::deserialize_case_definition(FIXTURE).unwrap()).unwrap()
}

fn t(minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 5, 17, minute, 0).unwrap()
}

/// A repository holding the same shape as the SQLite rows: case body JSON
/// plus the stored sequence (the body's history length at save time).
#[derive(Debug, Default)]
struct FakeCaseRepository {
    rows: Mutex<HashMap<String, StoredRow>>,
}

#[derive(Debug, Clone)]
struct StoredRow {
    definition_id: String,
    sequence: u64,
    body: String,
}

impl FakeCaseRepository {
    fn new() -> Self {
        Self::default()
    }
}

impl CaseRepository for FakeCaseRepository {
    fn load(&self, case_id: &CaseId) -> Result<Option<CaseInstance>, RepoError> {
        let rows = self.rows.lock().unwrap();
        let Some(row) = rows.get(&case_id.to_string()) else {
            return Ok(None);
        };
        let case: CaseInstance =
            serde_json::from_str(&row.body).map_err(|error| RepoError::Deserialize {
                case_id: case_id.to_string(),
                message: error.to_string(),
            })?;
        if case.id != *case_id {
            return Err(RepoError::Corrupt {
                case_id: case_id.to_string(),
                message: "case id does not match the row key".to_owned(),
            });
        }
        if case.definition_id.to_string() != row.definition_id {
            return Err(RepoError::Corrupt {
                case_id: case_id.to_string(),
                message: "definition id does not match the row".to_owned(),
            });
        }
        if case.history().len() as u64 != row.sequence {
            return Err(RepoError::Corrupt {
                case_id: case_id.to_string(),
                message: "sequence does not match the body history length".to_owned(),
            });
        }
        Ok(Some(case))
    }

    fn save(&self, case: &CaseInstance, expected_sequence: Option<u64>) -> Result<(), RepoError> {
        let body = serde_json::to_string(case).map_err(|error| RepoError::Serialize {
            case_id: case.id.to_string(),
            message: error.to_string(),
        })?;
        let sequence = case.history().len() as u64;
        let row = StoredRow {
            definition_id: case.definition_id.to_string(),
            sequence,
            body,
        };
        let mut rows = self.rows.lock().unwrap();
        match expected_sequence {
            None => {
                let key = case.id.to_string();
                if rows.contains_key(&key) {
                    return Err(RepoError::AlreadyExists { case_id: key });
                }
                rows.insert(key, row);
                Ok(())
            }
            Some(expected) => {
                let key = case.id.to_string();
                let Some(stored) = rows.get(&key) else {
                    return Err(RepoError::NotFound { case_id: key });
                };
                if stored.sequence != expected {
                    return Err(RepoError::Conflict {
                        case_id: key,
                        expected: Some(expected),
                        actual: Some(stored.sequence),
                    });
                }
                rows.insert(key, row);
                Ok(())
            }
        }
    }

    fn delete(&self, case_id: &CaseId) -> Result<bool, RepoError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .remove(&case_id.to_string())
            .is_some())
    }

    fn list(&self) -> Result<Vec<CaseId>, RepoError> {
        let mut ids: Vec<CaseId> = self.rows.lock().unwrap().keys().map(CaseId::new).collect();
        ids.sort();
        Ok(ids)
    }
}

/// Records every notification (case id + records) in call order.
#[derive(Debug, Default)]
struct Recorder {
    calls: Mutex<Vec<(String, Vec<CaseEventRecord>)>>,
}

impl Recorder {
    fn calls(&self) -> Vec<(String, Vec<CaseEventRecord>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl CaseEventSubscriber for Recorder {
    fn on_events(&self, case_id: &CaseId, events: &[CaseEventRecord]) {
        self.calls
            .lock()
            .unwrap()
            .push((case_id.to_string(), events.to_vec()));
    }
}

/// start → Suspend → Resume → case file create (sentry-driven enable) →
/// Terminate: instance-id-free case-level actions plus one case file write,
/// so two runs of the flow are directly comparable.
fn drive(service: &CaseService, case_id: &CaseId, mut tick: u32) -> Vec<CaseUpdate> {
    let mut updates = Vec::new();
    updates.push(service.start_case(case_id.clone(), t(tick)).unwrap());
    tick += 1;
    updates.push(
        service
            .apply_case(case_id, CaseAction::SuspendCase, t(tick))
            .unwrap(),
    );
    tick += 1;
    updates.push(
        service
            .apply_case(case_id, CaseAction::ResumeCase, t(tick))
            .unwrap(),
    );
    tick += 1;
    updates.push(
        service
            .apply_case(
                case_id,
                CaseAction::CaseFileCreate(
                    CaseFileItemId::new("trust_deed"),
                    Some(json!({"deedNumber": "D-7", "executionDate": "2026-09-05"})),
                ),
                t(tick),
            )
            .unwrap(),
    );
    updates
}

/// Plan item states per definition, sorted (instance ids are fresh per
/// start, so equality is compared per definition + state).
fn plan_snapshot(case: &CaseInstance) -> Vec<(String, String)> {
    let mut snapshot: Vec<(String, String)> = case
        .plan_items
        .values()
        .map(|item| {
            (
                item.definition_id.to_string(),
                format!("{:?}", item.state()),
            )
        })
        .collect();
    snapshot.sort();
    snapshot
}

// ---------------------------------------------------------------------------
// Repository trait contract (fake, in-memory)
// ---------------------------------------------------------------------------

#[test]
fn save_new_then_load_is_a_lossless_roundtrip() {
    let repository = FakeCaseRepository::new();
    let engine = engine();
    let (case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
    repository.save(&case, None).unwrap();
    let loaded = repository.load(&CaseId::new("c1")).unwrap().unwrap();
    assert_eq!(loaded, case);
}

#[test]
fn roundtrip_after_progressed_applies_is_lossless() {
    let repository = Arc::new(FakeCaseRepository::new());
    let engine = engine();
    let case_id = CaseId::new("c1");
    let service = CaseService::new(engine.clone(), repository.clone());
    let mut tick = 0;
    let updates = drive(&service, &case_id, tick);
    let final_case = updates.last().unwrap().case.clone();
    let reloaded = service.load(&case_id).unwrap().unwrap();
    assert_eq!(reloaded, final_case);
    assert!(reloaded.history().len() > 5);
    tick += 4;
    // The reloaded instance keeps accepting applies, and another
    // save/load round is still lossless.
    let update = service
        .apply_case(&case_id, CaseAction::SuspendCase, t(tick))
        .unwrap();
    assert!(update.case.history().len() > reloaded.history().len());
    let again = service.load(&case_id).unwrap().unwrap();
    assert_eq!(again, update.case);
}

#[test]
fn create_new_cas_semantics() {
    let repository = FakeCaseRepository::new();
    let engine = engine();
    let (case, _) = engine.start(CaseId::new("c1"), t(0)).unwrap();
    repository.save(&case, None).unwrap();
    assert_eq!(
        repository.save(&case, None),
        Err(RepoError::AlreadyExists {
            case_id: "c1".to_owned()
        })
    );
    // Overwrite-style save on a missing case is NotFound.
    let (ghost, _) = engine.start(CaseId::new("ghost"), t(1)).unwrap();
    assert_eq!(
        repository.save(&ghost, Some(0)),
        Err(RepoError::NotFound {
            case_id: "ghost".to_owned()
        })
    );
}

#[test]
fn stale_sequence_conflicts_with_the_stored_actual() {
    let repository = FakeCaseRepository::new();
    let engine = engine();
    let case_id = CaseId::new("c1");
    let (case, _) = engine.start(case_id.clone(), t(0)).unwrap();
    let shared_sequence = case.history().len() as u64;
    repository.save(&case, None).unwrap();

    // Two writers loaded the same state (two clones of the loaded case).
    let mut writer_a = repository.load(&case_id).unwrap().unwrap();
    let mut writer_b = repository.load(&case_id).unwrap().unwrap();
    assert_eq!(writer_a.history().len() as u64, shared_sequence);
    assert_eq!(writer_b.history().len() as u64, shared_sequence);

    // A advances and persists...
    engine
        .apply(&mut writer_a, CaseAction::SuspendCase, t(1))
        .unwrap();
    repository.save(&writer_a, Some(shared_sequence)).unwrap();
    let advanced_sequence = writer_a.history().len() as u64;

    // ...so B's save from the same loaded state conflicts, reporting the
    // stored sequence as `actual`.
    engine
        .apply(&mut writer_b, CaseAction::SuspendCase, t(2))
        .unwrap();
    assert_eq!(
        repository.save(&writer_b, Some(shared_sequence)),
        Err(RepoError::Conflict {
            case_id: "c1".to_owned(),
            expected: Some(shared_sequence),
            actual: Some(advanced_sequence),
        })
    );

    // Overwriting with the sequence actually stored succeeds.
    repository.save(&writer_b, Some(advanced_sequence)).unwrap();
    let reloaded = repository.load(&case_id).unwrap().unwrap();
    assert_eq!(reloaded.state(), CaseState::Suspended);
    assert_eq!(reloaded, writer_b);
}

#[test]
fn overwrite_with_the_correct_sequence_advances_the_stored_sequence() {
    let repository = FakeCaseRepository::new();
    let engine = engine();
    let case_id = CaseId::new("c1");
    let (mut case, _) = engine.start(case_id.clone(), t(0)).unwrap();
    let stored_sequence = case.history().len() as u64;
    repository.save(&case, None).unwrap();

    engine
        .apply(&mut case, CaseAction::SuspendCase, t(1))
        .unwrap();
    let advanced = case.history().len() as u64;
    repository.save(&case, Some(stored_sequence)).unwrap();
    let reloaded = repository.load(&case_id).unwrap().unwrap();
    assert_eq!(reloaded.history().len() as u64, advanced);
    assert_eq!(reloaded.state(), CaseState::Suspended);
}

#[test]
fn delete_and_list() {
    let repository = FakeCaseRepository::new();
    let engine = engine();
    let case_id = CaseId::new("c1");
    let service = CaseService::new(engine.clone(), Arc::new(repository));
    let _ = service.start_case(case_id.clone(), t(0)).unwrap();
    let _ = service.start_case(CaseId::new("c2"), t(1)).unwrap();
    let _ = service.start_case(CaseId::new("a3"), t(2)).unwrap();
    let repository = service.repository();
    assert_eq!(
        repository.list().unwrap(),
        vec![CaseId::new("a3"), CaseId::new("c1"), CaseId::new("c2")]
    );
    assert!(repository.delete(&CaseId::new("c1")).unwrap());
    assert!(!repository.delete(&CaseId::new("c1")).unwrap());
    assert_eq!(
        repository.list().unwrap(),
        vec![CaseId::new("a3"), CaseId::new("c2")]
    );
}

// ---------------------------------------------------------------------------
// CaseService: load → apply → save → notify
// ---------------------------------------------------------------------------

#[test]
fn start_case_persists_and_notifies_the_full_start_history() {
    let repository = Arc::new(FakeCaseRepository::new());
    let recorder = Arc::new(Recorder::default());
    let service = CaseService::new(engine(), repository.clone());
    service.register_subscriber(recorder.clone());

    let update = service.start_case(CaseId::new("c1"), t(0)).unwrap();
    assert!(!update.events.is_empty());
    assert_eq!(update.case.state(), CaseState::Active);
    for (index, record) in update.events.iter().enumerate() {
        assert_eq!(record.sequence, index as u64);
    }
    // The stored case equals the update.
    let reloaded = repository.load(&CaseId::new("c1")).unwrap().unwrap();
    assert_eq!(reloaded, update.case);

    // One notification with exactly the start records, in order.
    let calls = recorder.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "c1");
    assert_eq!(calls[0].1, update.events);
}

#[test]
fn starting_an_existing_case_fails_and_does_not_notify() {
    let repository = Arc::new(FakeCaseRepository::new());
    let recorder = Arc::new(Recorder::default());
    let service = CaseService::new(engine(), repository);
    service.register_subscriber(recorder.clone());
    let _ = service.start_case(CaseId::new("c1"), t(0)).unwrap();
    let error = service.start_case(CaseId::new("c1"), t(1)).unwrap_err();
    assert_eq!(
        error,
        ServiceError::CaseExists {
            case_id: "c1".to_owned()
        }
    );
    assert_eq!(recorder.calls().len(), 1, "no notification for the failure");
}

#[test]
fn apply_case_persists_and_notifies_exactly_the_applied_records() {
    let repository = Arc::new(FakeCaseRepository::new());
    let recorder = Arc::new(Recorder::default());
    let service = CaseService::new(engine(), repository.clone());
    service.register_subscriber(recorder.clone());
    let start = service.start_case(CaseId::new("c1"), t(0)).unwrap();
    let pre = start.case.history().len() as u64;

    // Case-level applies used to duplicate every record in the history; the
    // notification must carry exactly the records of this apply.
    let update = service
        .apply_case(&CaseId::new("c1"), CaseAction::SuspendCase, t(1))
        .unwrap();
    assert_eq!(update.case.state(), CaseState::Suspended);
    let expected_records: Vec<CaseEventRecord> = update
        .case
        .history()
        .iter()
        .skip(pre as usize)
        .cloned()
        .collect();
    assert_eq!(update.events, expected_records);
    for (offset, record) in update.events.iter().enumerate() {
        assert_eq!(record.sequence, pre + offset as u64);
    }

    let calls = recorder.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "c1");
    assert_eq!(calls[1].0, "c1");
    assert_eq!(calls[1].1, update.events, "notification == apply records");
    // The engine's returned event set for the same transition, applied to a
    // pristine clone, matches the notified record events.
    let mut control = start.case;
    let events = service
        .engine()
        .apply(&mut control, CaseAction::SuspendCase, t(1))
        .unwrap();
    let notified_events: Vec<_> = calls[1]
        .1
        .iter()
        .map(|record| record.event.clone())
        .collect();
    assert_eq!(notified_events, events);
}

#[test]
fn every_subscriber_receives_each_notification_in_registration_order() {
    let repository = Arc::new(FakeCaseRepository::new());
    let first = Arc::new(Recorder::default());
    let second = Arc::new(Recorder::default());
    let service = CaseService::new(engine(), repository);
    service.register_subscriber(first.clone());
    service.register_subscriber(second.clone());

    let start = service.start_case(CaseId::new("c1"), t(0)).unwrap();
    let applied = service
        .apply_case(&CaseId::new("c1"), CaseAction::SuspendCase, t(2))
        .unwrap();
    assert_eq!(applied.case.state(), CaseState::Suspended);

    // Both subscribers saw both persisted operations, in registration order,
    // with identical records.
    for recorder in [&first, &second] {
        let calls = recorder.calls();
        assert_eq!(calls.len(), 2, "start + suspend");
        assert_eq!(calls[0].1, start.events);
        assert_eq!(calls[1].1, applied.events);
    }
}

#[test]
fn engine_failures_are_neither_persisted_nor_notified() {
    let repository = Arc::new(FakeCaseRepository::new());
    let recorder = Arc::new(Recorder::default());
    let service = CaseService::new(engine(), repository.clone());
    service.register_subscriber(recorder.clone());
    let start = service.start_case(CaseId::new("c1"), t(0)).unwrap();

    let error = service
        .apply_case(
            &CaseId::new("c1"),
            CaseAction::Start(cmmn_core::ids::PlanItemInstanceId::new("ghost")),
            t(1),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        ServiceError::Engine(EngineError::Transition(
            cmmn_core::runtime::TransitionError::UnknownInstance { .. }
        ))
    ));

    // Nothing was persisted and nobody was notified.
    let reloaded = repository.load(&CaseId::new("c1")).unwrap().unwrap();
    assert_eq!(reloaded, start.case);
    assert_eq!(recorder.calls().len(), 1, "only the start was notified");
}

#[test]
fn applying_to_a_missing_case_is_not_found_and_stays_silent() {
    let service = CaseService::new(engine(), Arc::new(FakeCaseRepository::new()));
    let recorder = Arc::new(Recorder::default());
    service.register_subscriber(recorder.clone());
    let error = service
        .apply_case(&CaseId::new("ghost"), CaseAction::SuspendCase, t(0))
        .unwrap_err();
    assert_eq!(
        error,
        ServiceError::CaseNotFound {
            case_id: "ghost".to_owned()
        }
    );
    assert!(recorder.calls().is_empty());
}

#[test]
fn stale_writer_conflicts_and_retries_after_a_fresh_load() {
    // `CaseService::apply_case` loads immediately before applying, so a
    // conflict can only be lost by a writer that held its loaded copy while
    // another writer saved. Model that at the repository level: writer B
    // keeps its stale copy, writer A persists through the service, and B's
    // save from the stale copy conflicts. B then retries through the
    // service (which reloads) and wins.
    let repository = Arc::new(FakeCaseRepository::new());
    let engine = engine();
    let case_id = CaseId::new("c1");
    let service = CaseService::new(engine.clone(), repository.clone());
    let recorder = Arc::new(Recorder::default());
    service.register_subscriber(recorder.clone());
    let start = service.start_case(case_id.clone(), t(0)).unwrap();
    let shared_sequence = start.case.history().len() as u64;

    // Writer B holds a copy of the shared state...
    let mut stale_b = service.load(&case_id).unwrap().unwrap();
    assert_eq!(stale_b.history().len() as u64, shared_sequence);

    // ...writer A advances and persists through the service (notified)...
    let suspend_a = service
        .apply_case(&case_id, CaseAction::SuspendCase, t(1))
        .unwrap();

    // ...B works on its stale copy and its save conflicts.
    engine
        .apply(&mut stale_b, CaseAction::SuspendCase, t(2))
        .unwrap();
    let error = repository
        .save(&stale_b, Some(shared_sequence))
        .unwrap_err();
    assert!(matches!(
        error,
        RepoError::Conflict {
            expected: Some(expected),
            actual: Some(actual),
            ..
        } if expected == shared_sequence && actual > shared_sequence
    ));

    // B retries through the service: the fresh load sees A's save and the
    // resume succeeds; B is notified about its own apply only.
    let update = service
        .apply_case(&case_id, CaseAction::ResumeCase, t(3))
        .unwrap();
    assert_eq!(update.case.state(), CaseState::Active);
    let calls = recorder.calls();
    assert_eq!(calls.len(), 3, "start + A's suspend + B's retried resume");
    assert_eq!(calls[0].0, "c1");
    assert_eq!(calls[0].1, start.events);
    assert_eq!(calls[1].1, suspend_a.events);
    assert_eq!(calls[2].1, update.events);
}

#[test]
fn a_reloaded_case_continues_identically_to_an_in_memory_control() {
    // The engine is stateless w.r.t. instances: a case that was persisted,
    // reloaded into a *fresh* engine and service, and driven further must
    // behave exactly like an identical case that never left memory.
    let control_engine = engine();
    let (mut control, _) = control_engine.start(CaseId::new("control"), t(0)).unwrap();
    let mut tick = 1;
    for action in [
        CaseAction::SuspendCase,
        CaseAction::ResumeCase,
        CaseAction::CaseFileCreate(
            CaseFileItemId::new("trust_deed"),
            Some(json!({"deedNumber": "D-7"})),
        ),
    ] {
        control_engine.apply(&mut control, action, t(tick)).unwrap();
        tick += 1;
    }

    // Persisted side: session 1 runs up to the same point...
    let repository = Arc::new(FakeCaseRepository::new());
    let case_id = CaseId::new("c1");
    let service = CaseService::new(engine(), repository.clone());
    let mut updates = drive(&service, &case_id, 0);
    assert_eq!(updates.pop().unwrap().case.state(), CaseState::Active);
    assert_eq!(
        repository.load(&case_id).unwrap().unwrap().history().len(),
        control.history().len(),
        "same event count after the same actions"
    );

    // ...a "restart": a new engine (from the same definition) and service
    // over the same repository continues the case...
    let service = CaseService::new(engine(), repository.clone());
    let reloaded = service.load(&case_id).unwrap().unwrap();
    assert_eq!(
        plan_snapshot(&reloaded),
        plan_snapshot(&control),
        "reloaded state equals the control state"
    );

    // ...and the rest of the flow matches the control exactly.
    control_engine
        .apply(&mut control, CaseAction::SuspendCase, t(tick))
        .unwrap();
    service
        .apply_case(&case_id, CaseAction::SuspendCase, t(tick))
        .unwrap();
    tick += 1;
    control_engine
        .apply(&mut control, CaseAction::ResumeCase, t(tick))
        .unwrap();
    service
        .apply_case(&case_id, CaseAction::ResumeCase, t(tick))
        .unwrap();
    tick += 1;
    control_engine
        .apply(&mut control, CaseAction::TerminateCase, t(tick))
        .unwrap();
    let persisted = service
        .apply_case(&case_id, CaseAction::TerminateCase, t(tick))
        .unwrap();
    assert_eq!(persisted.case.state(), control.state());
    assert_eq!(
        plan_snapshot(&persisted.case),
        plan_snapshot(&control),
        "restarted case and control agree at the end"
    );
    assert_eq!(persisted.case.history().len(), control.history().len());
    for (index, record) in persisted.case.history().iter().enumerate() {
        assert_eq!(record.sequence, index as u64, "sequences stay contiguous");
    }
    // The last persisted state is reloadable.
    let reloaded = repository.load(&case_id).unwrap().unwrap();
    assert_eq!(reloaded.state(), control.state());
}
