//! Proves the fixture is serialized in exactly the shape the derived
//! cmmn-core serde impls produce, and that it roundtrips losslessly.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use cmmn_json::{from_str, from_value, parse_case_definition, to_string_pretty, to_value};

const FIXTURE: &str = include_str!("../fixtures/trust-onboarding.case.json");

#[test]
fn fixture_parses_and_validates() {
    let def = parse_case_definition(FIXTURE).unwrap();
    assert_eq!(def.id.to_string(), "trust_onboarding_v1");
    assert_eq!(def.name, "Trust Onboarding");
    // Re-validation on the parsed value must also hold.
    assert_eq!(def.validate(), Ok(()));
}

#[test]
fn fixture_structure_is_complete() {
    let def = parse_case_definition(FIXTURE).unwrap();

    // Roles, in document order.
    let role_keys: Vec<String> = def.roles.keys().map(|id| id.to_string()).collect();
    assert_eq!(
        role_keys,
        vec!["relationship_manager", "kyc_analyst", "compliance_officer"]
    );

    // Case file model: 12 items, 3 roots, nested children.
    assert_eq!(def.case_file_model.items.len(), 12);
    let roots: Vec<String> = def
        .case_file_model
        .children
        .iter()
        .map(|id| id.to_string())
        .collect();
    assert_eq!(roots, vec!["trust", "documents", "assessments"]);
    let trust = def
        .case_file_model
        .items
        .get(&cmmn_core::ids::CaseFileItemId::new("trust"))
        .unwrap();
    assert_eq!(trust.children.len(), 4);
    assert!(matches!(
        trust.multiplicity,
        cmmn_core::definition::Multiplicity::One
    ));

    // Plan model: root is a stage with 4 children.
    let plan_item_keys: Vec<String> = def
        .plan_model
        .plan_items
        .keys()
        .map(|id| id.to_string())
        .collect();
    assert_eq!(
        plan_item_keys,
        vec![
            "trust_onboarding_plan",
            "establish_trust",
            "collect_trust_deed",
            "identify_settlor",
            "identify_trustees",
            "verify",
            "verify_identity",
            "check_documents",
            "screen_sanctions",
            "verification_timeout",
            "kyc_complete",
            "risk_assessment",
            "enhanced_due_diligence",
            "legal_review",
        ]
    );

    // Sentry keys, in document order.
    let sentry_keys: Vec<String> = def
        .plan_model
        .sentries
        .keys()
        .map(|id| id.to_string())
        .collect();
    assert_eq!(
        sentry_keys,
        vec![
            "sentry_trust_deed_created",
            "sentry_trustees_updated",
            "sentry_verify_tasks_completed",
            "sentry_kyc_occurred",
            "sentry_beneficiaries_updated",
            "sentry_verification_timed_out",
        ]
    );
}

#[test]
fn fixture_serializes_back_to_exactly_the_committed_text() {
    let def = parse_case_definition(FIXTURE).unwrap();
    let reserialized = to_string_pretty(&def).unwrap();
    assert_eq!(
        reserialized,
        FIXTURE.trim_end(),
        "the committed fixture must be byte-identical to serde_json::to_string_pretty output"
    );
}

#[test]
fn fixture_json_shape_uses_variant_names_and_id_keyed_maps() {
    let def = parse_case_definition(FIXTURE).unwrap();
    let value = to_value(&def).unwrap();

    // Externally tagged kinds.
    assert_eq!(
        value["plan_model"]["plan_items"]["kyc_complete"]["kind"],
        serde_json::json!({"Milestone": {}})
    );
    assert_eq!(
        value["plan_model"]["plan_items"]["screen_sanctions"]["kind"],
        serde_json::json!({"Task": {"task_type": "User", "required_role": "compliance_officer", "planning_mode": "Manual"}})
    );
    assert_eq!(
        value["plan_model"]["plan_items"]["verification_timeout"]["kind"],
        serde_json::json!({"EventListener": {"Timer": {"duration_iso": "PT72H"}}})
    );

    // Enum values are bare variant-name strings.
    assert_eq!(
        value["case_file_model"]["items"]["trust"]["multiplicity"],
        "One"
    );

    // Externally tagged on-parts.
    assert_eq!(
        value["plan_model"]["sentries"]["sentry_kyc_occurred"]["on_parts"],
        serde_json::json!([{"PlanItem": {"source": "kyc_complete", "event": "Occur"}}])
    );
    assert_eq!(
        value["plan_model"]["sentries"]["sentry_trustees_updated"]["on_parts"],
        serde_json::json!([{"CaseFileItem": {"source": "trustees", "transition": "Update"}}])
    );

    // Skipped AST: if_part carries only language + source.
    assert_eq!(
        value["plan_model"]["sentries"]["sentry_trustees_updated"]["if_part"],
        serde_json::json!({"language": "Feel", "source": "count(trustees) > 0"})
    );
    assert_eq!(
        value["plan_model"]["sentries"]["sentry_kyc_occurred"]["if_part"],
        serde_json::Value::Null
    );

    // Maps are keyed by the identifier, and the key equals the payload id.
    for (key, item) in value["plan_model"]["plan_items"].as_object().unwrap() {
        assert_eq!(
            key.as_str(),
            item["id"].as_str().unwrap(),
            "map key must match the plan item id"
        );
    }
    for (key, role) in value["roles"].as_object().unwrap() {
        assert_eq!(
            key.as_str(),
            role["id"].as_str().unwrap(),
            "map key must match the role id"
        );
    }
}

#[test]
fn string_roundtrip_is_field_for_field_lossless() {
    let def = parse_case_definition(FIXTURE).unwrap();
    let json = to_string_pretty(&def).unwrap();
    let back: cmmn_core::definition::CaseDefinition = from_str(&json).unwrap();
    assert_eq!(back, def);

    // Map insertion order survives the string roundtrip.
    let keys_before: Vec<String> = def
        .plan_model
        .plan_items
        .keys()
        .map(|k| k.to_string())
        .collect();
    let keys_after: Vec<String> = back
        .plan_model
        .plan_items
        .keys()
        .map(|k| k.to_string())
        .collect();
    assert_eq!(keys_after, keys_before);
}

#[test]
fn value_roundtrip_is_field_for_field_lossless() {
    let def = parse_case_definition(FIXTURE).unwrap();
    let value = to_value(&def).unwrap();
    let back: cmmn_core::definition::CaseDefinition = from_value(value).unwrap();
    assert_eq!(
        back, def,
        "IndexMap equality is order-independent, so full PartialEq must hold"
    );
}

#[test]
fn value_roundtrip_sorts_map_keys_but_preserves_sequences() {
    let def = parse_case_definition(FIXTURE).unwrap();
    let value = to_value(&def).unwrap();

    // Quirk: serde_json without `preserve_order` sorts object keys, so map
    // ordering through `Value` is alphabetical, not insertion order.
    let role_keys: Vec<&str> = value["roles"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        role_keys,
        vec!["compliance_officer", "kyc_analyst", "relationship_manager"]
    );

    // Sequences (Vec fields) are untouched: stage children keep plan order.
    let root_children: Vec<&str> =
        value["plan_model"]["plan_items"]["trust_onboarding_plan"]["kind"]["Stage"]["children"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
    assert_eq!(
        root_children,
        vec![
            "establish_trust",
            "verify",
            "kyc_complete",
            "risk_assessment"
        ]
    );
}
