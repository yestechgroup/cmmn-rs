//! The loan-approval composition fixture (M2d): a DecisionTask with
//! parameter mappings proving the fixture is serialized in exactly the shape
//! the derived cmmn-core serde impls produce, roundtrips losslessly, and
//! rehydrates its mapping transformations.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use cmmn_core::definition::MappingDirection;
use cmmn_core::ids::PlanItemDefinitionId;
use cmmn_json::{from_str, parse_case_definition, rehydrate_case_definition, to_string_pretty};

const FIXTURE: &str = include_str!("../fixtures/loan-approval.case.json");

#[test]
fn fixture_parses_and_validates() {
    let def = parse_case_definition(FIXTURE).unwrap();
    assert_eq!(def.id.to_string(), "loan_approval_v1");
    assert_eq!(def.name, "Loan Approval");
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
fn fixture_carries_a_blocking_decision_task_with_mappings() {
    let def = parse_case_definition(FIXTURE).unwrap();
    let decide = def
        .plan_model
        .plan_items
        .get(&PlanItemDefinitionId::new("decide"))
        .unwrap();
    let cmmn_core::definition::PlanItemKind::Task(task) = &decide.kind else {
        panic!("decide must be a task");
    };
    let composition = task.composition.as_ref().expect("decide must be composed");
    let cmmn_core::definition::TaskComposition::Decision(decision) = composition else {
        panic!("decide must invoke a decision");
    };
    assert_eq!(decision.decision_ref.as_deref(), Some("eligibility_check"));
    assert!(decision.is_blocking);
    assert_eq!(decision.mappings.len(), 3);
    let directions: Vec<MappingDirection> = decision
        .mappings
        .iter()
        .map(|mapping| mapping.direction)
        .collect();
    assert_eq!(
        directions,
        vec![
            MappingDirection::Input,
            MappingDirection::Input,
            MappingDirection::Output
        ]
    );
    let amount = &decision.mappings[1];
    assert_eq!(amount.parameter, "amount");
    assert_eq!(amount.case_file_item.to_string(), "application");
    let transformation = amount.transformation.as_ref().unwrap();
    assert_eq!(transformation.source, "value.amount");
    // Plain serde parsing leaves the AST absent; rehydration restores it
    // (covered by the rehydration test below).
    assert!(transformation.ast().is_none());
}

#[test]
fn rehydration_restores_mapping_transformations() {
    let def = parse_case_definition(FIXTURE).unwrap();
    // Drop the ASTs (as plain serde deserialization does), then rehydrate.
    let json = to_string_pretty(&def).unwrap();
    let mut bare: cmmn_core::definition::CaseDefinition = from_str(&json).unwrap();
    rehydrate_case_definition(&mut bare).unwrap();
    let decide = bare
        .plan_model
        .plan_items
        .get(&PlanItemDefinitionId::new("decide"))
        .unwrap();
    let cmmn_core::definition::PlanItemKind::Task(task) = &decide.kind else {
        panic!("decide must be a task");
    };
    let cmmn_core::definition::TaskComposition::Decision(decision) =
        task.composition.as_ref().unwrap()
    else {
        panic!("decide must invoke a decision");
    };
    let amount = &decision.mappings[1];
    assert!(amount.transformation.as_ref().unwrap().ast().is_some());
}

#[test]
fn rehydration_reports_unparseable_transformations() {
    let mut def = parse_case_definition(FIXTURE).unwrap();
    let decide = def
        .plan_model
        .plan_items
        .get_mut(&PlanItemDefinitionId::new("decide"))
        .unwrap();
    let cmmn_core::definition::PlanItemKind::Task(task) = &mut decide.kind else {
        panic!("decide must be a task");
    };
    let cmmn_core::definition::TaskComposition::Decision(decision) =
        task.composition.as_mut().unwrap()
    else {
        panic!("decide must invoke a decision");
    };
    let amount = &mut decision.mappings[1];
    amount.transformation.as_mut().unwrap().source = "value.amount >".to_owned();
    let json = to_string_pretty(&def).unwrap();
    let mut bare: cmmn_core::definition::CaseDefinition = from_str(&json).unwrap();
    match rehydrate_case_definition(&mut bare) {
        Err(cmmn_json::JsonError::TransformationExpression {
            plan_item_id,
            parameter,
            ..
        }) => {
            assert_eq!(plan_item_id, "decide");
            assert_eq!(parameter, "amount");
        }
        other => panic!("expected a TransformationExpression error, got: {other:?}"),
    }
}
