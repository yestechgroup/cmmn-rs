//! Error-path coverage: Serde vs Validation vs Expression, plus generic
//! helper smoke tests on real case definitions.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use cmmn_core::definition::CaseDefinition;
use cmmn_json::{JsonError, from_str, from_value, parse_case_definition, to_value};

const FIXTURE: &str = include_str!("../fixtures/trust-onboarding.case.json");

#[test]
fn invalid_json_yields_serde_error() {
    match parse_case_definition("{\"id\": }") {
        Err(JsonError::Serde(_)) => {}
        other => panic!("expected Serde error, got: {other:?}"),
    }
}

#[test]
fn json_with_wrong_type_yields_serde_error() {
    // `roles` must be a map of Role objects, not a bare string.
    let broken = FIXTURE.replace(
        "\"compliance_officer\": {",
        "\"compliance_officer\": \"oops\", \"x\": {",
    );
    match parse_case_definition(&broken) {
        Err(JsonError::Serde(err)) => {
            assert!(
                err.is_data(),
                "expected a serde data (type mismatch) error: {err}"
            );
        }
        other => panic!("expected Serde error, got: {other:?}"),
    }
}

#[test]
fn unknown_role_reference_yields_validation_error() {
    let broken = FIXTURE.replace(
        "\"required_role\": \"kyc_analyst\"",
        "\"required_role\": \"ghost_analyst\"",
    );
    assert_ne!(broken, FIXTURE);
    match parse_case_definition(&broken) {
        Err(JsonError::Validation(cmmn_core::definition::DefinitionError::UnknownRole {
            role_id,
            ..
        })) => assert_eq!(role_id, "ghost_analyst"),
        other => panic!("expected Validation error, got: {other:?}"),
    }
}

#[test]
fn unknown_sentry_reference_yields_validation_error() {
    let broken = FIXTURE.replace(
        "\"sentry_ref\": \"sentry_kyc_occurred\"",
        "\"sentry_ref\": \"sentry_ghost\"",
    );
    assert_ne!(broken, FIXTURE);
    match parse_case_definition(&broken) {
        Err(JsonError::Validation(
            cmmn_core::definition::DefinitionError::UnknownCriterionSentry { sentry_id, .. },
        )) => assert_eq!(sentry_id, "sentry_ghost"),
        other => panic!("expected Validation error, got: {other:?}"),
    }
}

#[test]
fn helpers_roundtrip_the_whole_definition() {
    let def: CaseDefinition = from_str(FIXTURE).unwrap();
    let value = to_value(&def).unwrap();
    let back: CaseDefinition = from_value(value).unwrap();
    assert_eq!(back, def);
}
