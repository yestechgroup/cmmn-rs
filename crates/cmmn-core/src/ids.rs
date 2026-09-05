//! Strongly-typed identifiers for the CMMN metamodel.
//!
//! Every identifier is a transparently-serialized newtype over `String`,
//! so JSON round-trips keep them readable and stable.

/// Create a new identifier type backed by `String`.
#[macro_export]
macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            /// Create an identifier from anything string-like.
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
    };
}

define_id!(
    /// Uniquely identifies a [`crate::definition::CaseDefinition`].
    CaseDefinitionId
);
define_id!(
    /// Uniquely identifies a case definition revision (definition + version).
    CaseDefinitionVersionId
);
define_id!(
    /// Uniquely identifies a plan item definition within a case definition.
    PlanItemDefinitionId
);
define_id!(
    /// Uniquely identifies a sentry within a case definition.
    SentryId
);
define_id!(
    /// Uniquely identifies a criterion (entry/exit) within a case definition.
    CriterionId
);
define_id!(
    /// Uniquely identifies a case file item definition within a case file model.
    CaseFileItemId
);
define_id!(
    /// Uniquely identifies a role within a case definition.
    RoleId
);
define_id!(
    /// Uniquely identifies a running case instance.
    CaseId
);
define_id!(
    /// Uniquely identifies a plan item instance within a case instance.
    PlanItemInstanceId
);
define_id!(
    /// Uniquely identifies a case file item instance within a case instance.
    CaseFileItemInstanceId
);
define_id!(
    /// Uniquely identifies a planning table within a case definition.
    PlanningTableId
);
define_id!(
    /// Uniquely identifies a discretionary item within a case definition.
    DiscretionaryItemId
);
define_id!(
    /// Uniquely identifies an applicability rule within a case definition.
    ApplicabilityRuleId
);

/// Generate a fresh UUIDv4 string, used for runtime instance identifiers.
pub fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Allocates fresh identifiers for runtime instances
/// (`PlanItemInstanceId`s and `CaseFileItemInstanceId`s).
///
/// Instance creation — `CaseInstance::start`'s containment-tree
/// instantiation, repetition successors, and planned occurrences — used to
/// mint UUIDv4 ids directly (`new_uuid`), which made every run's instance
/// ids and event log unique even when everything else was identical. An
/// injected allocator makes the ids a *parameter* of a run instead: the
/// engine's decisions never depend on the concrete id strings (the replay
/// invariant), so feeding a deterministic allocator (e.g.
/// [`SequentialAllocator`]) produces fully reproducible instances and event
/// logs — the basis for golden tests, replay-based debugging, and
/// deterministic persistence round-trips.
///
/// The allocator is a plumbing parameter only; it is never stored on the
/// case (a serialized `CaseInstance` must stay free of allocation state).
/// Create a fresh one per deterministic run. When continuing a *loaded*
/// case (restored from a persisted snapshot), the allocator must resume the
/// numbering where the snapshot left off: with a [`SequentialAllocator`]
/// that is the number of instance ids the snapshot already holds (its plan
/// item + case file item instances), so freshly minted ids keep the
/// original numbering instead of colliding with existing ones.
pub trait IdAllocator {
    /// Returns the next fresh identifier.
    fn new_id(&mut self) -> String;
}

/// The default allocator: UUIDv4 strings (globally unique, non-deterministic).
///
/// This is what the allocator-free entry points (`CaseInstance::start`,
/// `CaseInstance::create_plan_item_instance`, and the engine's plain
/// `start`/`apply` methods) use, so existing callers keep minting UUIDs
/// exactly as before.
#[derive(Debug, Clone, Default)]
pub struct UuidAllocator;

impl IdAllocator for UuidAllocator {
    fn new_id(&mut self) -> String {
        new_uuid()
    }
}

/// A deterministic allocator issuing `"id-0"`, `"id-1"`, ... in allocation
/// order.
///
/// Two runs fed with fresh sequential allocators mint identical ids and —
/// because engine decisions are id-independent — produce byte-identical
/// cases and histories (pinned by the replay determinism tests). Useful for
/// reproducible runs, golden fixtures, and deterministic test scenarios.
#[derive(Debug, Clone, Default)]
pub struct SequentialAllocator {
    next: u64,
}

impl SequentialAllocator {
    /// An allocator whose next fresh id is `"id-{start}"`.
    ///
    /// To continue a persisted case deterministically, seed it with the
    /// number of instance ids the snapshot already holds
    /// (`plan_items + case_file items` of the loaded case).
    pub fn starting_at(start: u64) -> Self {
        Self { next: start }
    }

    /// The number of ids issued so far (== the next issued number).
    pub fn issued(&self) -> u64 {
        self.next
    }
}

impl IdAllocator for SequentialAllocator {
    fn new_id(&mut self) -> String {
        let id = format!("id-{}", self.next);
        self.next += 1;
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_and_from() {
        let id = CaseDefinitionId::new("case-1");
        assert_eq!(id.to_string(), "case-1");
        assert_eq!(CaseDefinitionId::from("x"), CaseDefinitionId::new("x"));
    }

    #[test]
    fn json_roundtrip_is_transparent() {
        let id = SentryId::new("Sentry_1");
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, "\"Sentry_1\"");
        let back: SentryId = serde_json::from_str(&json).unwrap();
        assert_eq!(back, id);
    }

    #[test]
    fn new_uuid_is_unique() {
        assert_ne!(new_uuid(), new_uuid());
    }
}
