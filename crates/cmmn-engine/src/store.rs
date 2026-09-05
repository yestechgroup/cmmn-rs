//! Case persistence and change notification (M3).
//!
//! The unit of persistence is the whole running case: [`CaseInstance`]
//! (plan items, case file, and the event log) is serde, so repositories
//! store and restore it wholesale. Optimistic concurrency is provided by a
//! per-case *sequence* — the number of records in the stored history at the
//! last save, i.e. the sequence number the engine would assign next — and a
//! compare-and-swap [`CaseRepository::save`]: the caller states the sequence
//! it loaded, and the save fails with [`RepoError::Conflict`] when another
//! writer has since advanced the case. The engine's statelessness
//! invariant (replay derives sentry state from `case.history()`) makes a
//! restored instance continue correctly on the same or any other engine
//! built from the same definition (DESIGN.md).
//!
//! Change notification is a synchronous seam: [`CaseService`] wraps an
//! engine and a repository and drives `start_case` / `apply_case` as
//! load → apply → save → notify. Subscribers registered on the service
//! receive the exact [`CaseEventRecord`]s appended by the successful
//! operation (the history slice of the apply), with their stored sequences,
//! *after* the case has durably been saved — a subscriber is therefore never
//! told about events that were not persisted. Fan-out to async consumers
//! (queues, websockets, ...) is the application's job; this crate stays
//! synchronous and embedded.
//!
//! What is deliberately not here (deferred, see DESIGN.md "Persistence"): an
//! append-only event-sourced store with event-level queries (the snapshot
//! body *is* the row), event upcasting or schema migration, snapshot
//! compression/pruning, and per-event subscriber filtering.

use std::sync::{Arc, RwLock};

use chrono::{DateTime, Utc};
use cmmn_core::event::CaseEventRecord;
use cmmn_core::ids::{CaseId, IdAllocator, UuidAllocator};
use cmmn_core::runtime::CaseInstance;
use thiserror::Error;

use crate::action::CaseAction;
use crate::engine::CaseEngine;
use crate::error::EngineError;

/// A persistence backend for running cases.
///
/// Implementations must satisfy:
///
/// - [`CaseRepository::load`] returns the case exactly as the last
///   successful [`CaseRepository::save`] stored it (the snapshot body is the
///   source of truth; the engine derives everything else by replaying
///   `case.history()`).
/// - [`CaseRepository::save`] stores the case body together with its
///   sequence — `case.history().len()` — and compares-and-swaps on the
///   caller-supplied `expected_sequence`: `None` creates the case (failing
///   with [`RepoError::AlreadyExists`] when it is stored), `Some(sequence)`
///   overwrites an existing case (failing with [`RepoError::NotFound`] when
///   none is stored, and [`RepoError::Conflict`] when the stored sequence
///   differs). Save is atomic; concurrent writers racing on the same case
///   resolve by retrying from a fresh load.
///
/// All methods are synchronous and must be safe to call from several
/// threads (`&self` + interior synchronization).
pub trait CaseRepository: Send + Sync {
    /// Loads the stored case, if any.
    fn load(&self, case_id: &CaseId) -> Result<Option<CaseInstance>, RepoError>;

    /// Stores `case` (creating or overwriting it, see the trait docs).
    fn save(&self, case: &CaseInstance, expected_sequence: Option<u64>) -> Result<(), RepoError>;

    /// Removes the stored case; returns whether one was stored.
    fn delete(&self, case_id: &CaseId) -> Result<bool, RepoError>;

    /// The case ids of every stored case, sorted for deterministic iteration.
    fn list(&self) -> Result<Vec<CaseId>, RepoError>;
}

/// A failure raised by a [`CaseRepository`] or the [`CaseService`] built on
/// one.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum RepoError {
    /// The case is not stored (an overwrite-style save targeted it).
    #[error("no case `{case_id}` is stored")]
    NotFound {
        /// The missing case id.
        case_id: String,
    },
    /// A create-style save targeted a case that is already stored.
    #[error("case `{case_id}` is already stored")]
    AlreadyExists {
        /// The already-stored case id.
        case_id: String,
    },
    /// Optimistic-concurrency failure: the stored sequence differs from the
    /// sequence the caller loaded (`expected`); `actual` is what is stored.
    #[error(
        "optimistic-concurrency conflict on case `{case_id}`: expected sequence `{expected:?}`, stored sequence `{actual:?}`"
    )]
    Conflict {
        /// The contended case id.
        case_id: String,
        /// The sequence the caller believed was stored (`None` = create-new).
        expected: Option<u64>,
        /// The sequence actually stored (`None` = not stored).
        actual: Option<u64>,
    },
    /// The case body could not be serialized for storage.
    #[error("case `{case_id}` could not be serialized: {message}")]
    Serialize {
        /// The case id.
        case_id: String,
        /// Why serialization failed.
        message: String,
    },
    /// A stored case body could not be deserialized.
    #[error("stored case `{case_id}` could not be deserialized: {message}")]
    Deserialize {
        /// The case id.
        case_id: String,
        /// Why deserialization failed.
        message: String,
    },
    /// A stored row is internally inconsistent (e.g. its sequence column
    /// disagrees with its body's history).
    #[error("stored case `{case_id}` is corrupt: {message}")]
    Corrupt {
        /// The case id.
        case_id: String,
        /// The inconsistency.
        message: String,
    },
    /// The underlying storage failed (I/O, SQLite, ...). The message is a
    /// string so `RepoError` stays `Clone` — the concrete cause is logged
    /// by the backend.
    #[error("repository backend error: {message}")]
    Backend {
        /// What the backend reported.
        message: String,
    },
}

/// A synchronous change-notification hook for in-process subscribers.
///
/// [`CaseService`] invokes every registered subscriber with the case id and
/// the `[CaseEventRecord]`s appended by a successful `start_case` or
/// `apply_case`, in registration order, after the case has been durably
/// saved. The records carry their stored, contiguous sequence numbers;
/// subscribers observe every case exactly once per operation and never see
/// events that were not persisted. A panic in a subscriber propagates to the
/// caller of the service operation.
pub trait CaseEventSubscriber: Send + Sync {
    /// Called after a case operation was persisted.
    fn on_events(&self, case_id: &CaseId, events: &[CaseEventRecord]);
}

/// The outcome of a [`CaseService`] operation: the updated case and the
/// records it just appended.
#[derive(Debug, Clone)]
pub struct CaseUpdate {
    /// The updated case instance (its history includes `events`).
    pub case: CaseInstance,
    /// The records appended by the operation, in sequence order.
    pub events: Vec<CaseEventRecord>,
}

/// A failure raised by a [`CaseService`] operation.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ServiceError {
    /// The underlying repository failed.
    #[error(transparent)]
    Repository(#[from] RepoError),
    /// The engine rejected the operation.
    #[error(transparent)]
    Engine(#[from] EngineError),
    /// `apply_case` targeted a case that is not stored.
    #[error("case `{case_id}` is not stored")]
    CaseNotFound {
        /// The missing case id.
        case_id: String,
    },
    /// `start_case` targeted a case that is already stored.
    #[error("case `{case_id}` is already stored")]
    CaseExists {
        /// The already-stored case id.
        case_id: String,
    },
}

/// The application-facing persistence facade: load → apply → save → notify.
///
/// A `CaseService` owns a [`CaseEngine`] (a validated case definition) and a
/// [`CaseRepository`], and exposes the two operations an application needs:
///
/// - [`CaseService::start_case`] starts a fresh case, saves it
///   (create-style), and notifies subscribers with the full start history.
/// - [`CaseService::apply_case`] loads the case, applies a [`CaseAction`],
///   saves it (compare-and-swap on the sequence that was loaded), and
///   notifies subscribers with exactly the records the apply appended.
///
/// Notification happens only after the save succeeded: an engine error
/// (nothing persisted, nobody notified) or a repository conflict (the
/// operation must be retried from a fresh [`CaseService::load`]) leave
/// subscribers silent. Subscribers are registered on the service
/// (`register_subscriber`) and invoked synchronously in registration order;
/// the service itself is `Send + Sync` and safe to share behind an `Arc`
/// across threads — optimistic concurrency turns concurrent writers on one
/// case into one winner and `RepoError::Conflict`s for the others.
pub struct CaseService {
    engine: CaseEngine,
    repository: Arc<dyn CaseRepository>,
    subscribers: RwLock<Vec<Arc<dyn CaseEventSubscriber>>>,
}

impl std::fmt::Debug for CaseService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaseService")
            .field("engine", &self.engine)
            .field("repository", &"<dyn CaseRepository>")
            .field(
                "subscribers",
                &self.subscribers.read().map_or(0, |s| s.len()),
            )
            .finish()
    }
}

impl CaseService {
    /// Builds a service driving `engine` over `repository`.
    pub fn new(engine: CaseEngine, repository: Arc<dyn CaseRepository>) -> Self {
        Self {
            engine,
            repository,
            subscribers: RwLock::new(Vec::new()),
        }
    }

    /// The engine driving the cases (e.g. to look up instances by
    /// definition before constructing an action).
    pub fn engine(&self) -> &CaseEngine {
        &self.engine
    }

    /// The repository backing this service.
    pub fn repository(&self) -> &dyn CaseRepository {
        &*self.repository
    }

    /// Registers `subscriber` for change notifications (may be called at any
    /// time; notifications begin with the next operation).
    pub fn register_subscriber(&self, subscriber: Arc<dyn CaseEventSubscriber>) {
        if let Ok(mut subscribers) = self.subscribers.write() {
            subscribers.push(subscriber);
        }
    }

    /// Loads the stored case, if any.
    pub fn load(&self, case_id: &CaseId) -> Result<Option<CaseInstance>, RepoError> {
        self.repository.load(case_id)
    }

    /// Starts a case and persists it. Instance ids are minted with the
    /// default [`UuidAllocator`]; for reproducible runs use
    /// [`CaseService::start_case_with_allocator`].
    ///
    /// Fails with [`ServiceError::CaseExists`] when `case_id` is already
    /// stored; in that case nothing is written and no subscriber is
    /// notified. On success subscribers receive the case's full start
    /// history (sequence 0 .. n).
    pub fn start_case(
        &self,
        case_id: CaseId,
        at: DateTime<Utc>,
    ) -> Result<CaseUpdate, ServiceError> {
        let mut allocator = UuidAllocator;
        self.start_case_with_allocator(case_id, at, &mut allocator)
    }

    /// [`CaseService::start_case`] with an injected [`IdAllocator`] for
    /// every instance id minted while starting the case.
    pub fn start_case_with_allocator(
        &self,
        case_id: CaseId,
        at: DateTime<Utc>,
        allocator: &mut dyn IdAllocator,
    ) -> Result<CaseUpdate, ServiceError> {
        let (case, _) = self.engine.start_with_allocator(case_id, at, allocator)?;
        let records = case.history().to_vec();
        match self.repository.save(&case, None) {
            Ok(()) => {}
            Err(RepoError::AlreadyExists { .. }) => {
                return Err(ServiceError::CaseExists {
                    case_id: case.id.to_string(),
                });
            }
            Err(error) => return Err(ServiceError::Repository(error)),
        }
        self.notify(&case.id, &records);
        Ok(CaseUpdate {
            case,
            events: records,
        })
    }

    /// Applies `action` to the stored case and persists the result. Instance
    /// ids are minted with the default [`UuidAllocator`]; for reproducible
    /// runs (also across repository reloads) use
    /// [`CaseService::apply_case_with_allocator`].
    ///
    /// Loads the case, applies the action, and saves with the sequence that
    /// was loaded — so two writers that both loaded the same state cannot
    /// overwrite each other: the loser gets a [`RepoError::Conflict`] and
    /// must retry from a fresh load. Only a successful, persisted apply
    /// notifies the subscribers, with exactly the appended records.
    pub fn apply_case(
        &self,
        case_id: &CaseId,
        action: CaseAction,
        at: DateTime<Utc>,
    ) -> Result<CaseUpdate, ServiceError> {
        let mut allocator = UuidAllocator;
        self.apply_case_with_allocator(case_id, action, at, &mut allocator)
    }

    /// [`CaseService::apply_case`] with an injected [`IdAllocator`] for
    /// every instance id the apply mints.
    pub fn apply_case_with_allocator(
        &self,
        case_id: &CaseId,
        action: CaseAction,
        at: DateTime<Utc>,
        allocator: &mut dyn IdAllocator,
    ) -> Result<CaseUpdate, ServiceError> {
        let Some(mut case) = self.repository.load(case_id)? else {
            return Err(ServiceError::CaseNotFound {
                case_id: case_id.to_string(),
            });
        };
        let expected = case.history().len() as u64;
        self.engine
            .apply_with_allocator(&mut case, action, at, allocator)?;
        self.repository.save(&case, Some(expected))?;
        let records = case.history()[expected as usize..].to_vec();
        self.notify(&case.id, &records);
        Ok(CaseUpdate {
            case,
            events: records,
        })
    }

    fn notify(&self, case_id: &CaseId, records: &[CaseEventRecord]) {
        let Ok(subscribers) = self.subscribers.read() else {
            return;
        };
        if subscribers.is_empty() || records.is_empty() {
            return;
        }
        for subscriber in subscribers.iter() {
            subscriber.on_events(case_id, records);
        }
    }
}
