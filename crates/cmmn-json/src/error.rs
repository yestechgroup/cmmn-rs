//! Error type for the JSON boundary.

use cmmn_core::definition::DefinitionError;
use cmmn_core::expression::ExpressionError;
use thiserror::Error;

/// An error raised while parsing, validating, or rehydrating a case
/// definition.
#[derive(Debug, Error)]
pub enum JsonError {
    /// The input is not valid JSON or does not match the shape of the
    /// target type.
    #[error("invalid JSON: {0}")]
    Serde(#[from] serde_json::Error),
    /// The JSON parsed successfully but the case definition is
    /// structurally invalid.
    #[error("invalid case definition: {0}")]
    Validation(#[from] DefinitionError),
    /// An if-part expression could not be rehydrated into a FEEL AST.
    #[error("cannot rehydrate if-part of sentry `{sentry_id}`: {source}")]
    Expression {
        /// The sentry whose if-part failed to parse.
        sentry_id: String,
        /// The underlying expression error.
        #[source]
        source: ExpressionError,
    },
    /// A plan item rule condition could not be rehydrated into a FEEL AST.
    #[error("cannot rehydrate {rule} of plan item `{plan_item_id}`: {source}")]
    RuleExpression {
        /// The plan item whose rule failed to parse.
        plan_item_id: String,
        /// The rule name (`manual_activation_rule`, `required_rule`, or
        /// `repetition_rule`).
        rule: &'static str,
        /// The underlying expression error.
        #[source]
        source: ExpressionError,
    },
    /// An applicability rule condition could not be rehydrated into a FEEL AST.
    #[error("cannot rehydrate condition of applicability rule `{rule_id}`: {source}")]
    ApplicabilityExpression {
        /// The applicability rule whose condition failed to parse.
        rule_id: String,
        /// The underlying expression error.
        #[source]
        source: ExpressionError,
    },
    /// A parameter mapping transformation could not be rehydrated into a
    /// FEEL AST (M2d).
    #[error(
        "cannot rehydrate transformation of parameter mapping `{parameter}` on task `{plan_item_id}`: {source}"
    )]
    TransformationExpression {
        /// The task carrying the mapping.
        plan_item_id: String,
        /// The mapping's parameter name.
        parameter: String,
        /// The underlying expression error.
        #[source]
        source: ExpressionError,
    },
}
