//! Milestone definitions.

/// Definition of a milestone plan item.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct MilestoneDefinition {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_through_json() {
        let json = serde_json::to_string(&MilestoneDefinition {}).unwrap();
        assert_eq!(json, "{}");
        let back: MilestoneDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(back, MilestoneDefinition {});
    }
}
