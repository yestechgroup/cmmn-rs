//! FEEL expression handling.
//!
//! Expressions are data, not closures: [`Expression`] stores the original
//! source text plus a parsed FEEL AST (skipped during serialization).
//! Parsing happens eagerly at model-load time via `dsntk-feel-parser`,
//! evaluation via `dsntk-feel-evaluator`.

mod scope;

pub use scope::{feel_scope_from_json, feel_value_to_json};

use std::sync::Arc;

use dsntk_feel::FeelScope;
use dsntk_feel::values::Value;
use thiserror::Error;

/// The expression language of an [`Expression`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ExpressionLanguage {
    /// FEEL (Friendly Enough Expression Language), as defined by DMN 1.x.
    Feel,
}

/// An error produced while parsing or evaluating an [`Expression`].
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ExpressionError {
    /// The expression language is not supported by this engine build.
    #[error("unsupported expression language: {language:?}")]
    UnsupportedLanguage {
        /// The unsupported language.
        language: ExpressionLanguage,
    },
    /// The expression source could not be parsed.
    #[error("failed to parse FEEL expression `{expression}`: {message}")]
    Parse {
        /// The offending expression source.
        expression: String,
        /// Parser diagnostic.
        message: String,
    },
    /// The expression could not be evaluated against the given scope.
    #[error("failed to evaluate FEEL expression `{expression}`: {message}")]
    Evaluation {
        /// The offending expression source.
        expression: String,
        /// Evaluator diagnostic.
        message: String,
    },
    /// The expression evaluated to a non-boolean value where a boolean was required.
    #[error("FEEL expression `{expression}` evaluated to non-boolean value: {result}")]
    NotBoolean {
        /// The offending expression source.
        expression: String,
        /// The non-boolean result, formatted.
        result: String,
    },
    /// Case file data could not be converted into a FEEL scope.
    #[error("cannot convert data to FEEL scope: {message}")]
    DataConversion {
        /// Conversion diagnostic.
        message: String,
    },
}

/// A parsed expression kept as data.
///
/// The AST is skipped during serialization; a deserialized expression
/// re-parses its source on evaluation. Equality compares only the
/// language and source, not the derived AST.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Expression {
    /// The language of [`Expression::source`].
    pub language: ExpressionLanguage,
    /// The expression source text.
    pub source: String,
    /// Parsed AST; `None` after deserialization until re-parsed.
    #[serde(skip)]
    pub(crate) ast: Option<Arc<dsntk_feel_parser::AstNode>>,
}

impl PartialEq for Expression {
    fn eq(&self, other: &Self) -> bool {
        self.language == other.language && self.source == other.source
    }
}

impl Expression {
    /// Parses `source` in `language`, failing early on syntax errors.
    pub fn parse(
        language: ExpressionLanguage,
        source: impl Into<String>,
    ) -> Result<Self, ExpressionError> {
        let source = source.into();
        let ast = parse_feel(&source)?;
        Ok(Self {
            language,
            source,
            ast: Some(Arc::new(ast)),
        })
    }

    /// Returns the eagerly parsed AST, if present.
    ///
    /// Useful for inspection; evaluation parses against the runtime scope instead.
    pub fn ast(&self) -> Option<&dsntk_feel_parser::AstNode> {
        self.ast.as_deref()
    }

    /// Evaluates this expression against `scope` and requires a boolean result.
    ///
    /// Used for sentry if-parts.
    pub fn evaluate_bool(&self, scope: &FeelScope) -> Result<bool, ExpressionError> {
        match self.evaluate(scope)? {
            Value::Boolean(flag) => Ok(flag),
            other => Err(ExpressionError::NotBoolean {
                expression: self.source.clone(),
                result: other.to_string(),
            }),
        }
    }

    /// Evaluates this expression against `scope` and converts the result
    /// into a JSON value (the inverse of `feel_scope_from_json`).
    ///
    /// Used by the engine for parameter-mapping transformation expressions
    /// (M2d), whose results are written to the case file; FEEL values
    /// without a JSON representation are rejected with
    /// [`ExpressionError::DataConversion`].
    pub fn evaluate_json(&self, scope: &FeelScope) -> Result<serde_json::Value, ExpressionError> {
        let value = self.evaluate(scope)?;
        feel_value_to_json(&value).map_err(|err| ExpressionError::DataConversion {
            message: err.to_string(),
        })
    }

    /// Evaluates this expression against `scope`.
    ///
    /// The expression is parsed against `scope` so the FEEL lexer can
    /// resolve dotted paths (e.g. `risk.rating`) from the actual data keys;
    /// the eagerly parsed [`Expression::source`] AST from
    /// [`Expression::parse`] serves as load-time syntax validation only.
    ///
    /// A traced evaluation failure (a null carrying a message) is reported
    /// as [`ExpressionError::Evaluation`].
    pub fn evaluate(&self, scope: &FeelScope) -> Result<Value, ExpressionError> {
        let node =
            dsntk_feel_parser::parse_expression(scope, &self.source, false).map_err(|err| {
                ExpressionError::Parse {
                    expression: self.source.clone(),
                    message: err.to_string(),
                }
            })?;
        match dsntk_feel_evaluator::evaluate(scope, &node) {
            Value::Null(Some(message)) => Err(ExpressionError::Evaluation {
                expression: self.source.clone(),
                message,
            }),
            value => Ok(value),
        }
    }
}

/// Parses an expression in the default FEEL scope.
fn parse_feel(source: &str) -> Result<dsntk_feel_parser::AstNode, ExpressionError> {
    dsntk_feel_parser::parse_expression(&FeelScope::default(), source, false).map_err(|err| {
        ExpressionError::Parse {
            expression: source.to_owned(),
            message: err.to_string(),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn scope() -> FeelScope {
        feel_scope_from_json(&json!({
            "trustees": 3,
            "risk": { "rating": "high" },
            "active": true
        }))
        .unwrap()
    }

    #[test]
    fn language_serializes_as_string() {
        let json = serde_json::to_string(&ExpressionLanguage::Feel).unwrap();
        assert_eq!(json, "\"Feel\"");
        let back: ExpressionLanguage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, ExpressionLanguage::Feel);
    }

    #[test]
    fn parse_ok_stores_ast() {
        let expr = Expression::parse(ExpressionLanguage::Feel, "trustees > 0").unwrap();
        assert_eq!(expr.source, "trustees > 0");
        assert!(expr.ast.is_some());
    }

    #[test]
    fn parse_reports_syntax_errors() {
        let err = Expression::parse(ExpressionLanguage::Feel, "trustees >").unwrap_err();
        assert!(matches!(err, ExpressionError::Parse { .. }));
    }

    #[test]
    fn evaluate_bool_true_false() {
        let scope = scope();
        let yes = Expression::parse(ExpressionLanguage::Feel, "trustees > 0").unwrap();
        let no = Expression::parse(ExpressionLanguage::Feel, "trustees > 10").unwrap();
        assert!(yes.evaluate_bool(&scope).unwrap());
        assert!(!no.evaluate_bool(&scope).unwrap());
    }

    #[test]
    fn evaluate_nested_path_comparison() {
        let scope = scope();
        let expr = Expression::parse(ExpressionLanguage::Feel, "risk.rating = \"high\"").unwrap();
        assert!(expr.evaluate_bool(&scope).unwrap());
    }

    #[test]
    fn evaluate_bool_rejects_non_boolean_result() {
        let scope = scope();
        let expr = Expression::parse(ExpressionLanguage::Feel, "trustees").unwrap();
        let err = expr.evaluate_bool(&scope).unwrap_err();
        assert!(matches!(err, ExpressionError::NotBoolean { .. }));
    }

    #[test]
    fn evaluate_unknown_name_is_an_evaluation_error() {
        let scope = feel_scope_from_json(&json!({})).unwrap();
        let expr = Expression::parse(ExpressionLanguage::Feel, "missing_entry").unwrap();
        let err = expr.evaluate(&scope).unwrap_err();
        assert!(matches!(err, ExpressionError::Evaluation { .. }));
    }

    #[test]
    fn evaluate_converts_json_scalars() {
        let scope = scope();
        let flag = Expression::parse(ExpressionLanguage::Feel, "active").unwrap();
        assert_eq!(flag.evaluate(&scope).unwrap(), Value::Boolean(true));
        let count = Expression::parse(ExpressionLanguage::Feel, "trustees").unwrap();
        let Value::Number(number) = count.evaluate(&scope).unwrap() else {
            panic!("expected a number");
        };
        assert_eq!(number.to_string(), "3");
        let rating = Expression::parse(ExpressionLanguage::Feel, "risk.rating").unwrap();
        assert_eq!(
            rating.evaluate(&scope).unwrap(),
            Value::String("high".to_owned())
        );
    }

    #[test]
    fn serde_roundtrip_skips_ast_but_preserves_source() {
        let expr = Expression::parse(ExpressionLanguage::Feel, "trustees > 0").unwrap();
        let json = serde_json::to_string(&expr).unwrap();
        assert!(!json.contains("ast"));
        let back: Expression = serde_json::from_str(&json).unwrap();
        assert_eq!(back.language, ExpressionLanguage::Feel);
        assert_eq!(back.source, "trustees > 0");
        assert!(back.ast.is_none());
        assert!(back.evaluate_bool(&scope()).unwrap());
    }
}
