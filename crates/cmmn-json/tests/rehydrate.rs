//! Verifies FEEL AST rehydration of sentry if-parts.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use cmmn_json::{
    JsonError, deserialize_case_definition, parse_case_definition, rehydrate_case_definition,
    serialize_case_definition,
};

const FIXTURE: &str = include_str!("../fixtures/trust-onboarding.case.json");

fn if_part_sources(def: &cmmn_core::definition::CaseDefinition) -> Vec<(String, bool)> {
    def.plan_model
        .sentries
        .values()
        .filter_map(|sentry| {
            sentry
                .if_part
                .as_ref()
                .map(|expr| (sentry.id.to_string(), expr.ast().is_some()))
        })
        .collect()
}

#[test]
fn deserialized_if_parts_have_no_ast() {
    let def = parse_case_definition(FIXTURE).unwrap();
    let states = if_part_sources(&def);
    assert_eq!(states.len(), 2, "the fixture has two if-parts");
    assert!(
        states.iter().all(|(_, has_ast)| !has_ast),
        "deserialization must drop the skipped ASTs: {states:?}"
    );
}

#[test]
fn rehydrate_restores_all_if_part_asts() {
    let mut def = parse_case_definition(FIXTURE).unwrap();
    rehydrate_case_definition(&mut def).unwrap();
    let states = if_part_sources(&def);
    assert_eq!(states.len(), 2);
    assert!(
        states.iter().all(|(_, has_ast)| *has_ast),
        "rehydration must restore every if-part AST: {states:?}"
    );
    // Equality ignores ASTs, so rehydration is invisible to PartialEq.
    let pristine = parse_case_definition(FIXTURE).unwrap();
    assert_eq!(def, pristine);
}

#[test]
fn rehydrate_reports_bad_feel_with_sentry_context() {
    let broken = FIXTURE.replace(
        "\"source\": \"count(trustees) > 0\"",
        "\"source\": \"trustees >>>\"",
    );
    assert_ne!(broken, FIXTURE, "the mutation must apply");

    let mut def = parse_case_definition(&broken).unwrap();
    match rehydrate_case_definition(&mut def) {
        Err(JsonError::Expression { sentry_id, source }) => {
            assert_eq!(sentry_id, "sentry_trustees_updated");
            assert!(
                source.to_string().contains("trustees >>>"),
                "the underlying error must name the expression: {source}"
            );
        }
        other => panic!("expected Expression error, got: {other:?}"),
    }
}

#[test]
fn rehydrate_restores_plan_item_rule_condition_asts() {
    // The fixture's screen_sanctions carries a manual activation rule with a
    // FEEL condition; kyc_complete carries a condition-less required rule.
    let mut def = parse_case_definition(FIXTURE).unwrap();
    let control = def
        .plan_model
        .plan_items
        .get(&cmmn_core::ids::PlanItemDefinitionId::new(
            "screen_sanctions",
        ))
        .unwrap()
        .control
        .clone()
        .unwrap();
    let source = control
        .manual_activation_rule
        .as_ref()
        .unwrap()
        .condition
        .as_ref()
        .unwrap()
        .source
        .clone();
    assert_eq!(source, "count(trustees) > 0");
    assert!(
        control
            .manual_activation_rule
            .as_ref()
            .unwrap()
            .condition
            .as_ref()
            .unwrap()
            .ast()
            .is_none(),
        "deserialization must drop the skipped AST"
    );
    assert!(
        def.plan_model
            .plan_items
            .get(&cmmn_core::ids::PlanItemDefinitionId::new("kyc_complete"))
            .unwrap()
            .control
            .as_ref()
            .unwrap()
            .required_rule
            .as_ref()
            .unwrap()
            .condition
            .is_none(),
        "a condition-less rule stays condition-less"
    );

    rehydrate_case_definition(&mut def).unwrap();
    let rehydrated = def
        .plan_model
        .plan_items
        .get(&cmmn_core::ids::PlanItemDefinitionId::new(
            "screen_sanctions",
        ))
        .unwrap()
        .control
        .as_ref()
        .unwrap()
        .manual_activation_rule
        .as_ref()
        .unwrap()
        .condition
        .clone()
        .unwrap();
    assert!(
        rehydrated.ast().is_some(),
        "rehydration must restore rule condition ASTs"
    );
}

#[test]
fn rehydrate_reports_bad_feel_with_rule_context() {
    // Mutate only the rule condition (the sentry if-part with the same
    // source is left intact and rehydrates first).
    let broken = FIXTURE.replace(
        "\"manual_activation_rule\": {
            \"condition\": {
              \"language\": \"Feel\",
              \"source\": \"count(trustees) > 0\"
            }
          }",
        "\"manual_activation_rule\": {
            \"condition\": {
              \"language\": \"Feel\",
              \"source\": \"trustees >>>\"
            }
          }",
    );
    assert_ne!(broken, FIXTURE, "the mutation must apply");
    let mut def = parse_case_definition(&broken).unwrap();
    match rehydrate_case_definition(&mut def) {
        Err(JsonError::RuleExpression {
            plan_item_id,
            rule,
            source,
        }) => {
            assert_eq!(plan_item_id, "screen_sanctions");
            assert_eq!(rule, "manual_activation_rule");
            assert!(source.to_string().contains("trustees >>>"));
        }
        other => panic!("expected RuleExpression error, got: {other:?}"),
    }
}

#[test]
fn deserialize_case_definition_is_a_rehydrated_inverse_of_serialize() {
    let def = parse_case_definition(FIXTURE).unwrap();
    let json = serialize_case_definition(&def).unwrap();
    let back = deserialize_case_definition(&json).unwrap();
    assert_eq!(back, def);
    assert!(
        if_part_sources(&back).iter().all(|(_, has_ast)| *has_ast),
        "deserialize_case_definition must rehydrate"
    );
}
