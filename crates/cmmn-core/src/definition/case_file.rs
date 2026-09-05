//! The case file model: hierarchical data item definitions.

use indexmap::IndexMap;

use crate::ids::CaseFileItemId;

/// The case file model: the data items a case operates on.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CaseFileModel {
    /// All case file item definitions, flat.
    pub items: IndexMap<CaseFileItemId, CaseFileItemDefinition>,
    /// Identifiers of the root case file item definitions.
    pub children: Vec<CaseFileItemId>,
}

/// Definition of a case file item.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CaseFileItemDefinition {
    /// Unique identifier within the case definition.
    pub id: CaseFileItemId,
    /// Human-readable name.
    pub name: String,
    /// Allowed multiplicity of instances of this item.
    pub multiplicity: Multiplicity,
    /// Identifiers of the child case file item definitions.
    pub children: Vec<CaseFileItemId>,
    /// Named properties carried by this item.
    pub properties: Vec<PropertyDefinition>,
}

/// The multiplicity of a case file item (CMMN 1.1 §5.5.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Multiplicity {
    /// Exactly one.
    One,
    /// Zero or one.
    ZeroOrOne,
    /// One or more.
    OneOrMore,
    /// Zero or more.
    ZeroOrMore,
}

/// A named property of a case file item.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PropertyDefinition {
    /// The property name.
    pub name: String,
    /// The property type name.
    pub type_name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> CaseFileModel {
        let child = CaseFileItemDefinition {
            id: CaseFileItemId::new("cfi_child"),
            name: "Attachment".to_owned(),
            multiplicity: Multiplicity::ZeroOrMore,
            children: Vec::new(),
            properties: vec![PropertyDefinition {
                name: "mimeType".to_owned(),
                type_name: "string".to_owned(),
            }],
        };
        let root = CaseFileItemDefinition {
            id: CaseFileItemId::new("cfi_root"),
            name: "Folder".to_owned(),
            multiplicity: Multiplicity::One,
            children: vec![CaseFileItemId::new("cfi_child")],
            properties: Vec::new(),
        };
        CaseFileModel {
            items: IndexMap::from([
                (CaseFileItemId::new("cfi_root"), root),
                (CaseFileItemId::new("cfi_child"), child),
            ]),
            children: vec![CaseFileItemId::new("cfi_root")],
        }
    }

    #[test]
    fn roundtrips_through_json() {
        let model = sample();
        let json = serde_json::to_string(&model).unwrap();
        let back: CaseFileModel = serde_json::from_str(&json).unwrap();
        assert_eq!(back, model);
    }

    #[test]
    fn multiplicity_serializes_as_string() {
        let json = serde_json::to_string(&Multiplicity::ZeroOrMore).unwrap();
        assert_eq!(json, "\"ZeroOrMore\"");
    }
}
