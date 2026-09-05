//! Case role definitions.

use crate::ids::RoleId;

/// A role that case participants can take on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Role {
    /// Unique identifier within the case definition.
    pub id: RoleId,
    /// Human-readable name.
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_through_json() {
        let role = Role {
            id: RoleId::new("claimant"),
            name: "Claimant".to_owned(),
        };
        let json = serde_json::to_string(&role).unwrap();
        assert_eq!(json, r#"{"id":"claimant","name":"Claimant"}"#);
        let back: Role = serde_json::from_str(&json).unwrap();
        assert_eq!(back, role);
    }
}
