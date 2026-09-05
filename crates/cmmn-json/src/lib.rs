//! JSON serialization boundary for the canonical [`cmmn_core`]
//! intermediate representation.
//!
//! cmmn-core derives its serde impls directly on the canonical types, so
//! the JSON format is exactly the shape those derives produce:
//!
//! - IDs are `#[serde(transparent)]` newtypes: plain JSON strings.
//! - `IndexMap<...Id, T>` fields serialize as JSON objects keyed by the
//!   identifier, in insertion order.
//! - Simple enums serialize as their Rust variant names (`"Complete"`,
//!   `"Update"`, `"ZeroOrOne"`, `"User"`, `"Feel"`); structured enums
//!   ([`cmmn_core::definition::PlanItemKind`],
//!   [`cmmn_core::definition::OnPart`],
//!   [`cmmn_core::definition::EventListenerDefinition`]) are externally
//!   tagged (`{"Stage":{...}}`).
//! - [`cmmn_core::expression::Expression`] serializes as
//!   `{"language":"Feel","source":"..."}`; the parsed FEEL AST is skipped
//!   and must be restored with [`rehydrate_case_definition`] before engine
//!   evaluation.
//!
//! One quirk: this workspace builds serde_json *without* the
//! `preserve_order` feature, so [`to_value`] sorts object keys
//! alphabetically (its `Map` is a `BTreeMap`). Typed
//! [`from_str`] / [`to_string_pretty`] do not go through `Value` and fully
//! preserve `IndexMap` insertion order.
//!
//! Entry points: [`parse_case_definition`] (parse + validate),
//! [`deserialize_case_definition`] (parse + validate + rehydrate), and
//! [`serialize_case_definition`]; plus generic [`from_str`], [`from_value`],
//! [`to_value`], [`to_string_pretty`] helpers.

mod error;

pub use error::JsonError;

use cmmn_core::definition::CaseDefinition;
use cmmn_core::expression::Expression;
use serde::Serialize;
use serde::de::DeserializeOwned;

/// Deserializes a value of any serializable type from a JSON string.
pub fn from_str<T: DeserializeOwned>(json: &str) -> Result<T, JsonError> {
    serde_json::from_str(json).map_err(JsonError::from)
}

/// Converts a [`serde_json::Value`] into a value of any deserializable type.
pub fn from_value<T: DeserializeOwned>(value: serde_json::Value) -> Result<T, JsonError> {
    serde_json::from_value(value).map_err(JsonError::from)
}

/// Converts a value of any serializable type into a [`serde_json::Value`].
pub fn to_value<T: Serialize + ?Sized>(value: &T) -> Result<serde_json::Value, JsonError> {
    serde_json::to_value(value).map_err(JsonError::from)
}

/// Serializes a value of any serializable type to a pretty-printed JSON string.
pub fn to_string_pretty<T: Serialize + ?Sized>(value: &T) -> Result<String, JsonError> {
    serde_json::to_string_pretty(value).map_err(JsonError::from)
}

/// Parses a JSON case definition and validates its structure.
///
/// The FEEL ASTs of sentry if-parts are *not* restored; call
/// [`rehydrate_case_definition`] before evaluating the case, or use
/// [`deserialize_case_definition`] which does both.
pub fn parse_case_definition(json: &str) -> Result<CaseDefinition, JsonError> {
    let def: CaseDefinition = from_str(json)?;
    def.validate()?;
    Ok(def)
}

/// Restores the in-memory FEEL ASTs of every sentry if-part, plan item rule
/// condition, applicability rule condition, and parameter mapping
/// transformation.
///
/// Serialization skips the eagerly parsed AST of an
/// [`Expression`](cmmn_core::expression::Expression), so a deserialized
/// definition carries if-parts, rule conditions, applicability rule
/// conditions, and mapping transformations with no AST. This walks every
/// sentry in the plan model, every rule in the plan items'
/// [`PlanItemControl`](cmmn_core::definition::PlanItemControl)s, every
/// [`ApplicabilityRule`](cmmn_core::definition::ApplicabilityRule)
/// condition, and the parameter mapping transformations of Process/Case/
/// Decision tasks (M2d), re-parsing each via
/// [`Expression::parse`](cmmn_core::expression::Expression::parse) and
/// failing on FEEL syntax errors. The case file model carries no expressions
/// and needs no rehydration.
pub fn rehydrate_case_definition(def: &mut CaseDefinition) -> Result<(), JsonError> {
    for sentry in def.plan_model.sentries.values_mut() {
        if let Some(if_part) = &mut sentry.if_part {
            let reparsed =
                Expression::parse(if_part.language, if_part.source.clone()).map_err(|source| {
                    JsonError::Expression {
                        sentry_id: sentry.id.to_string(),
                        source,
                    }
                })?;
            *if_part = reparsed;
        }
    }
    for item in def.plan_model.plan_items.values_mut() {
        let Some(control) = &mut item.control else {
            continue;
        };
        for (rule, name) in [
            (
                &mut control.manual_activation_rule,
                "manual_activation_rule",
            ),
            (&mut control.required_rule, "required_rule"),
            (&mut control.repetition_rule, "repetition_rule"),
        ] {
            let Some(rule) = rule else {
                continue;
            };
            let Some(condition) = &mut rule.condition else {
                continue;
            };
            let reparsed = Expression::parse(condition.language, condition.source.clone())
                .map_err(|source| JsonError::RuleExpression {
                    plan_item_id: item.id.to_string(),
                    rule: name,
                    source,
                })?;
            *condition = reparsed;
        }
    }
    for rule in def.plan_model.applicability_rules.values_mut() {
        let Some(condition) = &mut rule.condition else {
            continue;
        };
        let reparsed =
            Expression::parse(condition.language, condition.source.clone()).map_err(|source| {
                JsonError::ApplicabilityExpression {
                    rule_id: rule.id.to_string(),
                    source,
                }
            })?;
        *condition = reparsed;
    }
    for item in def.plan_model.plan_items.values_mut() {
        let cmmn_core::definition::PlanItemKind::Task(task) = &mut item.kind else {
            continue;
        };
        let Some(composition) = &mut task.composition else {
            continue;
        };
        for mapping in composition.mappings_mut() {
            let Some(transformation) = &mut mapping.transformation else {
                continue;
            };
            let reparsed =
                Expression::parse(transformation.language, transformation.source.clone()).map_err(
                    |source| JsonError::TransformationExpression {
                        plan_item_id: item.id.to_string(),
                        parameter: mapping.parameter.clone(),
                        source,
                    },
                )?;
            *transformation = reparsed;
        }
    }
    Ok(())
}

/// Serializes a case definition to pretty-printed JSON.
pub fn serialize_case_definition(def: &CaseDefinition) -> Result<String, JsonError> {
    to_string_pretty(def)
}

/// Deserializes a case definition from JSON: parse, validate, and rehydrate.
///
/// The full-fidelity inverse of [`serialize_case_definition`] for engine
/// use: the returned definition is structurally valid and its if-part
/// FEEL ASTs are restored.
pub fn deserialize_case_definition(json: &str) -> Result<CaseDefinition, JsonError> {
    let mut def = parse_case_definition(json)?;
    rehydrate_case_definition(&mut def)?;
    Ok(def)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use cmmn_core::definition::{
        CaseFileItemTransition, CaseFileModel, CasePlanModel, Criterion, DefinitionError,
        EventListenerDefinition, MilestoneDefinition, Multiplicity, PlanItemDefinition,
        PlanItemKind, PlanningMode, Role, Sentry, StageDefinition, TaskDefinition, TaskType,
    };
    use cmmn_core::expression::ExpressionLanguage;
    use cmmn_core::ids::{CaseDefinitionId, PlanItemDefinitionId, RoleId, SentryId};

    #[test]
    fn simple_enums_serialize_as_variant_name_strings() {
        assert_eq!(
            serde_json::to_string(&cmmn_core::definition::PlanItemTransition::Complete).unwrap(),
            "\"Complete\""
        );
        assert_eq!(
            serde_json::to_string(&CaseFileItemTransition::Update).unwrap(),
            "\"Update\""
        );
        assert_eq!(
            serde_json::to_string(&Multiplicity::ZeroOrOne).unwrap(),
            "\"ZeroOrOne\""
        );
        assert_eq!(serde_json::to_string(&TaskType::User).unwrap(), "\"User\"");
        assert_eq!(
            serde_json::to_string(&ExpressionLanguage::Feel).unwrap(),
            "\"Feel\""
        );
    }

    #[test]
    fn structured_enums_serialize_externally_tagged() {
        assert_eq!(
            serde_json::to_string(&PlanItemKind::Milestone(MilestoneDefinition {})).unwrap(),
            "{\"Milestone\":{}}"
        );
        assert_eq!(
            serde_json::to_string(&EventListenerDefinition::User).unwrap(),
            "\"User\""
        );
        assert_eq!(
            serde_json::to_string(&EventListenerDefinition::Timer {
                duration_iso: Some("PT72H".to_owned())
            })
            .unwrap(),
            "{\"Timer\":{\"duration_iso\":\"PT72H\"}}"
        );
    }

    #[test]
    fn sentry_if_part_serializes_without_ast_and_null_when_absent() {
        let sentry = Sentry {
            id: SentryId::new("s_1"),
            on_parts: Vec::new(),
            if_part: Some(Expression::parse(ExpressionLanguage::Feel, "true").unwrap()),
        };
        assert_eq!(
            serde_json::to_string(&sentry).unwrap(),
            "{\"id\":\"s_1\",\"on_parts\":[],\"if_part\":{\"language\":\"Feel\",\"source\":\"true\"}}"
        );

        let mut absent = sentry.clone();
        absent.if_part = None;
        assert_eq!(
            serde_json::to_string(&absent).unwrap(),
            "{\"id\":\"s_1\",\"on_parts\":[],\"if_part\":null}"
        );
    }

    #[test]
    fn generic_helpers_smoke_test() {
        let role = Role {
            id: RoleId::new("kyc_analyst"),
            name: "KYC Analyst".to_owned(),
        };
        let value = to_value(&role).unwrap();
        assert_eq!(value["name"], "KYC Analyst");
        let back: Role = from_value(value).unwrap();
        assert_eq!(back, role);

        let json = to_string_pretty(&role).unwrap();
        let back: Role = from_str(&json).unwrap();
        assert_eq!(back, role);
    }

    #[test]
    fn to_value_sorts_map_keys_without_preserve_order_feature() {
        // serde_json is built WITHOUT its `preserve_order` feature in this
        // workspace, so its `Map` is a BTreeMap: any JSON object produced or
        // consumed via `serde_json::Value` has alphabetically sorted keys.
        // Typed `from_str`/`to_string_pretty` paths do NOT go through
        // `Value` and fully preserve `IndexMap` insertion order.
        let map: serde_json::Map<String, serde_json::Value> =
            from_str(r#"{"zulu": 1, "alpha": 2, "mike": 3}"#).unwrap();
        let keys: Vec<&String> = map.keys().collect();
        assert_eq!(keys, vec!["alpha", "mike", "zulu"]);
    }

    #[test]
    fn parse_case_definition_reports_validation_failures() {
        let mut def = minimal_case_with_stage_root();
        def.plan_model.plan_items.insert(
            PlanItemDefinitionId::new("task_1"),
            PlanItemDefinition {
                id: PlanItemDefinitionId::new("task_1"),
                name: "Task 1".to_owned(),
                kind: PlanItemKind::Task(TaskDefinition {
                    task_type: TaskType::User,
                    required_role: None,
                    planning_mode: PlanningMode::None,
                    composition: None,
                }),
                entry_criteria: vec![Criterion {
                    id: cmmn_core::ids::CriterionId::new("crit_1"),
                    sentry_ref: SentryId::new("sentry_ghost"),
                }],
                exit_criteria: Vec::new(),
                control: None,
            },
        );

        let json = to_string_pretty(&def).unwrap();
        let parsed: CaseDefinition = from_str(&json).unwrap();
        assert!(matches!(
            parsed.validate(),
            Err(DefinitionError::UnknownCriterionSentry { .. })
        ));
        match parse_case_definition(&json) {
            Err(JsonError::Validation(definition_error)) => assert!(matches!(
                definition_error,
                DefinitionError::UnknownCriterionSentry { .. }
            )),
            other => panic!("expected Validation error, got: {other:?}"),
        }
    }

    #[test]
    fn invalid_json_reports_serde_error() {
        match parse_case_definition("{ definitely not json") {
            Err(JsonError::Serde(_)) => {}
            other => panic!("expected Serde error, got: {other:?}"),
        }
    }

    /// Builds a minimal valid case definition skeleton with a stage root.
    fn minimal_case_with_stage_root() -> CaseDefinition {
        let root_id = PlanItemDefinitionId::new("root");
        let root = PlanItemDefinition {
            id: root_id.clone(),
            name: "Root".to_owned(),
            kind: PlanItemKind::Stage(StageDefinition {
                children: vec![],
                auto_complete: false,
            }),
            entry_criteria: vec![],
            exit_criteria: vec![],
            control: None,
        };
        CaseDefinition {
            id: CaseDefinitionId::new("case_1"),
            name: "Minimal".to_owned(),
            case_file_model: CaseFileModel {
                items: Default::default(),
                children: vec![],
            },
            plan_model: CasePlanModel {
                id: root_id.clone(),
                name: "Plan".to_owned(),
                plan_items: [(root_id, root)].into_iter().collect(),
                sentries: Default::default(),
                planning_tables: Default::default(),
                discretionary_items: Default::default(),
                applicability_rules: Default::default(),
                auto_complete: false,
            },
            roles: Default::default(),
        }
    }
}
