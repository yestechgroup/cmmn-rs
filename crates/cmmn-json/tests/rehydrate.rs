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
