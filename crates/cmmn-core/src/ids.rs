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
