//! SQLite-backed [`CaseRepository`](crate::store::CaseRepository) reference
//! implementation (feature `sqlite`, bundled SQLite via rusqlite).
//!
//! ## Storage model
//!
//! One row per running case; the row body is the serialized
//! [`CaseInstance`] JSON snapshot (the whole case: plan items, case file,
//! and event log) plus the case's *sequence* — the number of records in the
//! stored history, i.e. the sequence number the engine would assign next.
//! The sequence column drives optimistic concurrency: overwriting saves use
//! a single atomic conditional `UPDATE ... WHERE sequence = ?`, so two
//! writers that both loaded the same state cannot overwrite each other even
//! across separate connections to the same database file (the loser matches
//! no row and is reported a [`RepoError::Conflict`] with the actual stored
//! sequence).
//!
//! Each operation is a single SQL statement (no explicit transaction
//! needed: SQLite statements are atomic and a save writes the body and its
//! sequence together). Concurrent access from several threads is safe — the
//! connection is behind a mutex — and a `busy_timeout` turns lock contention
//! between processes/connections into a wait rather than a `SQLITE_BUSY`
//! error.
//!
//! ## Scope
//!
//! This is the reference implementation that proves the repository trait;
//! it is snapshot-based by design. An append-only event store (per-event
//! rows, replay/upcasting, snapshot compression) is deferred — see
//! DESIGN.md "Persistence (M3)".

use std::path::Path;
use std::sync::Mutex;

use cmmn_core::ids::CaseId;
use cmmn_core::runtime::CaseInstance;
use rusqlite::{Connection, OptionalExtension};

use crate::store::{CaseRepository, RepoError};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS cases (
    case_id       TEXT PRIMARY KEY,
    definition_id TEXT NOT NULL,
    sequence      INTEGER NOT NULL,
    body          TEXT NOT NULL
);
";

/// A [`CaseRepository`] storing cases as JSON rows in a SQLite database.
///
/// Open one with [`SqliteCaseRepository::open_in_memory`] (tests, embedded
/// ephemeral use) or [`SqliteCaseRepository::open`] (a file). A repository
/// owns a single connection; several repositories on the same database file
/// coordinate through SQLite's locking, and saves resolve concurrent
/// writers by sequence compare-and-swap.
pub struct SqliteCaseRepository {
    connection: Mutex<Connection>,
}

impl SqliteCaseRepository {
    /// Opens a repository over a fresh in-memory database (each open starts
    /// empty; nothing survives the connection).
    pub fn open_in_memory() -> Result<Self, RepoError> {
        let connection = Connection::open_in_memory().map_err(backend)?;
        Self::init(connection)
    }

    /// Opens a repository over the database file at `path`, creating it when
    /// missing.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, RepoError> {
        let connection = Connection::open(path).map_err(backend)?;
        Self::init(connection)
    }

    fn init(connection: Connection) -> Result<Self, RepoError> {
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(backend)?;
        connection.execute_batch(SCHEMA).map_err(backend)?;
        Ok(Self {
            connection: Mutex::new(connection),
        })
    }
}

impl CaseRepository for SqliteCaseRepository {
    fn load(&self, case_id: &CaseId) -> Result<Option<CaseInstance>, RepoError> {
        let connection = self.connection.lock().map_err(poisoned)?;
        let row = connection
            .query_row(
                "SELECT definition_id, sequence, body FROM cases WHERE case_id = ?1",
                [case_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()
            .map_err(backend)?;
        let Some((definition_id, sequence, body)) = row else {
            return Ok(None);
        };
        let case: CaseInstance =
            serde_json::from_str(&body).map_err(|error| RepoError::Deserialize {
                case_id: case_id.to_string(),
                message: error.to_string(),
            })?;
        // Row/body consistency: the case id and definition must agree with
        // the row's, and the stored sequence with the body's history length
        // (the next sequence number the engine would assign).
        if case.id != *case_id {
            return Err(RepoError::Corrupt {
                case_id: case_id.to_string(),
                message: format!("row case_id `{case_id}` does not match body `{}`", case.id),
            });
        }
        if case.definition_id.to_string() != definition_id {
            return Err(RepoError::Corrupt {
                case_id: case_id.to_string(),
                message: format!(
                    "row definition_id `{definition_id}` does not match body `{}`",
                    case.definition_id
                ),
            });
        }
        let history_len = case.history().len() as i64;
        if history_len != sequence {
            return Err(RepoError::Corrupt {
                case_id: case_id.to_string(),
                message: format!(
                    "row sequence `{sequence}` does not match history length `{history_len}`"
                ),
            });
        }
        Ok(Some(case))
    }

    fn save(&self, case: &CaseInstance, expected_sequence: Option<u64>) -> Result<(), RepoError> {
        let body = serde_json::to_string(case).map_err(|error| RepoError::Serialize {
            case_id: case.id.to_string(),
            message: error.to_string(),
        })?;
        let case_id = case.id.to_string();
        let definition_id = case.definition_id.to_string();
        // The stored sequence is the body's history length: the number of
        // records in the log at this save (= the next assigned sequence).
        let sequence = case.history().len() as u64;
        let connection = self.connection.lock().map_err(poisoned)?;
        match expected_sequence {
            // Create: a single atomic INSERT; a duplicate primary key is an
            // AlreadyExists, never an overwrite.
            None => {
                let outcome = connection.execute(
                    "INSERT INTO cases (case_id, definition_id, sequence, body)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![case_id, definition_id, sequence as i64, body],
                );
                match outcome {
                    Ok(_) => Ok(()),
                    Err(rusqlite::Error::SqliteFailure(error, _))
                        if error.code == rusqlite::ffi::ErrorCode::ConstraintViolation =>
                    {
                        Err(RepoError::AlreadyExists { case_id })
                    }
                    Err(error) => Err(backend(error)),
                }
            }
            // Overwrite: compare-and-swap on the sequence in one atomic
            // statement. A zero-row update means the case was not stored,
            // was concurrently advanced, or is being re-saved unchanged —
            // read the stored sequence to tell the cases apart.
            Some(expected) => {
                let updated = connection
                    .execute(
                        "UPDATE cases
                         SET definition_id = ?2, sequence = ?3, body = ?4
                         WHERE case_id = ?1 AND sequence = ?5",
                        rusqlite::params![
                            case_id,
                            definition_id,
                            sequence as i64,
                            body,
                            expected as i64
                        ],
                    )
                    .map_err(backend)?;
                if updated > 0 {
                    return Ok(());
                }
                let actual = connection
                    .query_row(
                        "SELECT sequence FROM cases WHERE case_id = ?1",
                        [&case_id],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()
                    .map_err(backend)?
                    .map(|value| value as u64);
                match actual {
                    None => Err(RepoError::NotFound { case_id }),
                    // Nothing changed since the load: re-saving the same
                    // state is a no-op success.
                    Some(actual) if actual == expected => Ok(()),
                    Some(actual) => Err(RepoError::Conflict {
                        case_id,
                        expected: Some(expected),
                        actual: Some(actual),
                    }),
                }
            }
        }
    }

    fn delete(&self, case_id: &CaseId) -> Result<bool, RepoError> {
        let connection = self.connection.lock().map_err(poisoned)?;
        let removed = connection
            .execute(
                "DELETE FROM cases WHERE case_id = ?1",
                [case_id.to_string()],
            )
            .map_err(backend)?;
        Ok(removed > 0)
    }

    fn list(&self) -> Result<Vec<CaseId>, RepoError> {
        let connection = self.connection.lock().map_err(poisoned)?;
        let mut statement = connection
            .prepare("SELECT case_id FROM cases ORDER BY case_id")
            .map_err(backend)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(backend)?;
        let mut ids = Vec::new();
        for row in rows {
            ids.push(CaseId::new(row.map_err(backend)?));
        }
        Ok(ids)
    }
}

fn backend(error: rusqlite::Error) -> RepoError {
    RepoError::Backend {
        message: error.to_string(),
    }
}

fn poisoned<T>(error: std::sync::PoisonError<T>) -> RepoError {
    RepoError::Backend {
        message: format!("connection lock poisoned: {error}"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use chrono::Utc;

    use cmmn_core::runtime::CaseState;

    /// A minimal valid definition with one human task under the root stage.
    fn definition() -> cmmn_core::definition::CaseDefinition {
        use cmmn_core::definition::{
            CaseDefinition, CaseFileModel, CasePlanModel, PlanItemDefinition, PlanItemKind,
            StageDefinition, TaskDefinition, TaskType,
        };
        use cmmn_core::ids::{CaseDefinitionId, PlanItemDefinitionId};
        let task = PlanItemDefinition {
            id: PlanItemDefinitionId::new("task_t"),
            name: "task_t".to_owned(),
            kind: PlanItemKind::Task(TaskDefinition {
                task_type: TaskType::User,
                required_role: None,
                planning_mode: cmmn_core::definition::PlanningMode::None,
                composition: None,
            }),
            entry_criteria: Vec::new(),
            exit_criteria: Vec::new(),
            control: None,
        };
        let root = PlanItemDefinition {
            id: PlanItemDefinitionId::new("root"),
            name: "root".to_owned(),
            kind: PlanItemKind::Stage(StageDefinition {
                children: vec![PlanItemDefinitionId::new("task_t")],
                auto_complete: false,
            }),
            entry_criteria: Vec::new(),
            exit_criteria: Vec::new(),
            control: None,
        };
        let mut plan_items = indexmap::IndexMap::new();
        plan_items.insert(root.id.clone(), root);
        plan_items.insert(task.id.clone(), task);
        CaseDefinition {
            id: CaseDefinitionId::new("case_def"),
            name: "Persistence fixture".to_owned(),
            case_file_model: CaseFileModel {
                items: Default::default(),
                children: Vec::new(),
            },
            plan_model: CasePlanModel {
                id: PlanItemDefinitionId::new("root"),
                name: "Plan".to_owned(),
                plan_items,
                sentries: Default::default(),
                planning_tables: Default::default(),
                discretionary_items: Default::default(),
                applicability_rules: Default::default(),
                auto_complete: false,
            },
            roles: Default::default(),
        }
    }

    fn repo() -> SqliteCaseRepository {
        SqliteCaseRepository::open_in_memory().unwrap()
    }

    #[test]
    fn roundtrip_preserves_the_case_equally() {
        let repository = repo();
        let engine = crate::CaseEngine::new(definition()).unwrap();
        let (case, _) = engine.start(CaseId::new("c1"), Utc::now()).unwrap();
        let case_id = case.id.clone();
        repository.save(&case, None).unwrap();
        let loaded = repository.load(&case_id).unwrap().unwrap();
        assert_eq!(loaded, case);
    }

    #[test]
    fn create_new_then_overwrite_on_correct_sequence() {
        let repository = repo();
        let engine = crate::CaseEngine::new(definition()).unwrap();
        let case_id = CaseId::new("c1");
        let (mut case, _) = engine.start(case_id.clone(), Utc::now()).unwrap();
        let expected = case.history().len() as u64;
        repository.save(&case, None).unwrap();
        assert_eq!(
            repository.save(&case, None),
            Err(RepoError::AlreadyExists {
                case_id: "c1".to_owned()
            })
        );

        // Advance the case (a task start), then overwrite with the correct
        // expected sequence: the stored sequence follows the history.
        let task = crate::CaseEngine::find_instance(
            &case,
            &cmmn_core::ids::PlanItemDefinitionId::new("task_t"),
        )
        .unwrap();
        engine
            .apply(&mut case, crate::CaseAction::Start(task), Utc::now())
            .unwrap();
        repository.save(&case, Some(expected)).unwrap();
        let loaded = repository.load(&case_id).unwrap().unwrap();
        assert_eq!(loaded.history().len(), case.history().len());
    }

    #[test]
    fn second_save_from_the_same_loaded_state_conflicts() {
        let repository = repo();
        let engine = crate::CaseEngine::new(definition()).unwrap();
        let case_id = CaseId::new("c1");
        let (mut first, _) = engine.start(case_id.clone(), Utc::now()).unwrap();
        repository.save(&first, None).unwrap();

        // Writer B loads the same state as writer A...
        let mut second = repository.load(&case_id).unwrap().unwrap();
        let shared_expected = first.history().len() as u64;
        assert_eq!(second.history().len() as u64, shared_expected);

        // ...A advances and saves...
        let task = crate::CaseEngine::find_instance(
            &first,
            &cmmn_core::ids::PlanItemDefinitionId::new("task_t"),
        )
        .unwrap();
        engine
            .apply(&mut first, crate::CaseAction::Start(task), Utc::now())
            .unwrap();
        repository.save(&first, Some(shared_expected)).unwrap();

        // ...B's stale save conflicts with the advanced stored sequence.
        engine
            .apply(&mut second, crate::CaseAction::SuspendCase, Utc::now())
            .unwrap();
        let error = repository.save(&second, Some(shared_expected)).unwrap_err();
        assert_eq!(
            error,
            RepoError::Conflict {
                case_id: "c1".to_owned(),
                expected: Some(shared_expected),
                actual: Some(shared_expected + 1),
            }
        );
    }

    #[test]
    fn overwriting_an_absent_case_is_not_found() {
        let repository = repo();
        let engine = crate::CaseEngine::new(definition()).unwrap();
        let (case, _) = engine.start(CaseId::new("ghost"), Utc::now()).unwrap();
        let error = repository.save(&case, Some(0)).unwrap_err();
        assert_eq!(
            error,
            RepoError::NotFound {
                case_id: "ghost".to_owned()
            }
        );
    }

    #[test]
    fn delete_and_list() {
        let repository = repo();
        let engine = crate::CaseEngine::new(definition()).unwrap();
        for id in ["a", "b"] {
            let (case, _) = engine.start(CaseId::new(id), Utc::now()).unwrap();
            repository.save(&case, None).unwrap();
        }
        assert_eq!(
            repository.list().unwrap(),
            vec![CaseId::new("a"), CaseId::new("b")]
        );
        assert!(repository.delete(&CaseId::new("a")).unwrap());
        assert!(!repository.delete(&CaseId::new("a")).unwrap());
        assert_eq!(repository.list().unwrap(), vec![CaseId::new("b")]);
        assert!(repository.load(&CaseId::new("a")).unwrap().is_none());
    }

    #[test]
    fn load_rejects_inconsistent_and_undecodable_rows() {
        // A stored row whose sequence column disagrees with its body's
        // history, and a row with a garbage body, are reported instead of
        // silently loading a broken case.
        let path = std::env::temp_dir().join(format!(
            "cmmn-sqlite-corrupt-{}.db",
            cmmn_core::ids::new_uuid()
        ));
        {
            let connection = Connection::open(&path).unwrap();
            connection.execute_batch(SCHEMA).unwrap();
            let engine = crate::CaseEngine::new(definition()).unwrap();
            let (case, _) = engine.start(CaseId::new("c1"), Utc::now()).unwrap();
            let definition_id = case.definition_id.to_string();
            let body = serde_json::to_string(&case).unwrap();
            connection
                .execute(
                    "INSERT INTO cases (case_id, definition_id, sequence, body)
                     VALUES ('c1', ?1, ?2, ?3)",
                    rusqlite::params![definition_id, case.history().len() as i64 + 1, body],
                )
                .unwrap();
            connection
                .execute(
                    "INSERT INTO cases (case_id, definition_id, sequence, body)
                     VALUES ('c2', 'any', 1, 'not a case body')",
                    [],
                )
                .unwrap();
        }
        let repository = SqliteCaseRepository::open(&path).unwrap();
        let error = repository.load(&CaseId::new("c1")).unwrap_err();
        assert!(matches!(error, RepoError::Corrupt { .. }), "{error:?}");
        let error = repository.load(&CaseId::new("c2")).unwrap_err();
        assert!(matches!(error, RepoError::Deserialize { .. }), "{error:?}");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_reloaded_case_continues_correctly_after_a_restart() {
        let engine = crate::CaseEngine::new(definition()).unwrap();
        let at = |minute: u32| {
            chrono::TimeZone::with_ymd_and_hms(&chrono::Utc, 2026, 9, 5, 16, minute, 0).unwrap()
        };

        // Session 1: start, drive the task to Active, persist.
        let path = std::env::temp_dir().join(format!(
            "cmmn-sqlite-test-{}.db",
            cmmn_core::ids::new_uuid()
        ));
        let case_id = CaseId::new("c1");
        {
            let repository = SqliteCaseRepository::open(&path).unwrap();
            let service = crate::CaseService::new(engine.clone(), std::sync::Arc::new(repository));
            let update = service.start_case(case_id.clone(), at(0)).unwrap();
            let task = crate::CaseEngine::find_instance(
                &update.case,
                &cmmn_core::ids::PlanItemDefinitionId::new("task_t"),
            )
            .unwrap();
            let update = service
                .apply_case(&case_id, crate::CaseAction::Start(task), at(1))
                .unwrap();
            assert_eq!(update.case.state(), CaseState::Active);
            assert_eq!(update.case.history().len(), 3);
        }

        // Session 2 (a fresh engine built from the same definition — the
        // engine holds no instance state, so "restart" is just a reopen):
        // reload from the file and keep driving the case.
        let engine = crate::CaseEngine::new(definition()).unwrap();
        let repository = SqliteCaseRepository::open(&path).unwrap();
        let service = crate::CaseService::new(engine.clone(), std::sync::Arc::new(repository));
        let reloaded = service.load(&case_id).unwrap().unwrap();
        assert_eq!(reloaded.history().len(), 3);
        let task = crate::CaseEngine::find_instance(
            &reloaded,
            &cmmn_core::ids::PlanItemDefinitionId::new("task_t"),
        )
        .unwrap();
        let update = service
            .apply_case(&case_id, crate::CaseAction::Complete(task), at(2))
            .unwrap();
        assert_eq!(update.events.len(), 1); // PlanItemCompleted: no repetition, not auto-complete
        assert_eq!(update.case.state(), CaseState::Active);
        assert_eq!(update.events[0].sequence, 3);

        let update = service
            .apply_case(&case_id, crate::CaseAction::CompleteCase, at(3))
            .unwrap();
        assert_eq!(update.case.state(), CaseState::Completed);
        for (index, record) in update.case.history().iter().enumerate() {
            assert_eq!(record.sequence, index as u64);
        }
        std::fs::remove_file(&path).unwrap();
    }
}
