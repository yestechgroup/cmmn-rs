//! FEEL expression handling.
//!
//! Expressions are data, not closures: [`Expression`] stores the original
//! source text plus a parsed FEEL AST (skipped during serialization).
//! Parsing happens eagerly at model-load time via `dsntk-feel-parser`,
//! evaluation via `dsntk-feel-evaluator`.

mod scope;

pub use scope::{ScopeError, feel_scope_from_json, feel_value_to_json};

use std::fmt;
use std::sync::Arc;

use dsntk_feel::FeelScope;
use dsntk_feel::values::Value;
use serde::de::Visitor;
use thiserror::Error;

/// The expression language of an [`Expression`].
///
/// Only FEEL is supported by this engine build. The language is stored as
/// data (it round-trips through JSON as a plain string) so that definitions
/// written against other languages are *recognized and rejected* at parse
/// time with [`ExpressionError::UnsupportedLanguage`] instead of being
/// silently parsed as FEEL; a language name other than `Feel` is carried
/// verbatim in [`ExpressionLanguage::Unsupported`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ExpressionLanguage {
    /// FEEL (Friendly Enough Expression Language), as defined by DMN 1.x.
    Feel,
    /// A recognized-by-name language this build does not support.
    Unsupported(String),
}

impl fmt::Display for ExpressionLanguage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ExpressionLanguage::Feel => f.write_str("Feel"),
            ExpressionLanguage::Unsupported(name) => f.write_str(name),
        }
    }
}

/// Serializes as a plain string (`"Feel"` for FEEL, the raw name otherwise)
/// — byte-identical to the previous derive for every supported value.
impl serde::Serialize for ExpressionLanguage {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

/// Accepts any string: `"Feel"` becomes [`ExpressionLanguage::Feel`], any
/// other name becomes [`ExpressionLanguage::Unsupported`] (so an unsupported
/// language survives deserialization and is rejected later, at parse time,
/// with [`ExpressionError::UnsupportedLanguage`]).
impl<'de> serde::Deserialize<'de> for ExpressionLanguage {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LanguageVisitor;
        impl<'de> Visitor<'de> for LanguageVisitor {
            type Value = ExpressionLanguage;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an expression language name string")
            }
            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(match value {
                    "Feel" => ExpressionLanguage::Feel,
                    other => ExpressionLanguage::Unsupported(other.to_owned()),
                })
            }
        }
        deserializer.deserialize_str(LanguageVisitor)
    }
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
    ///
    /// The language is checked, not ignored: an unsupported language
    /// (anything but [`ExpressionLanguage::Feel`]) is rejected with
    /// [`ExpressionError::UnsupportedLanguage`] before any parsing happens.
    pub fn parse(
        language: ExpressionLanguage,
        source: impl Into<String>,
    ) -> Result<Self, ExpressionError> {
        let source = source.into();
        let unsupported = match &language {
            ExpressionLanguage::Feel => false,
            ExpressionLanguage::Unsupported(_) => true,
        };
        if unsupported {
            return Err(ExpressionError::UnsupportedLanguage { language });
        }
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

    /// Evaluates this expression as a **condition** (a sentry if-part):
    /// like [`Expression::evaluate_bool`], except that a FEEL null — untraced,
    /// or traced (an [`ExpressionError::Evaluation`], e.g. a path into data
    /// that does not exist yet such as `flags.mode` before `flags` has a
    /// `mode`) — is FALSE, following FEEL's "non-true is false" reading of
    /// conditions.
    ///
    /// A non-boolean, non-null result is still
    /// [`ExpressionError::NotBoolean`], and every other error (parse,
    /// unsupported language) propagates.
    pub fn evaluate_condition(&self, scope: &FeelScope) -> Result<bool, ExpressionError> {
        match self.evaluate(scope) {
            Ok(Value::Boolean(flag)) => Ok(flag),
            Ok(Value::Null(_)) | Err(ExpressionError::Evaluation { .. }) => Ok(false),
            Ok(other) => Err(ExpressionError::NotBoolean {
                expression: self.source.clone(),
                result: other.to_string(),
            }),
            Err(error) => Err(error),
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
        match &self.language {
            ExpressionLanguage::Feel => {}
            ExpressionLanguage::Unsupported(_) => {
                return Err(ExpressionError::UnsupportedLanguage {
                    language: self.language.clone(),
                });
            }
        }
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
    fn unsupported_language_names_roundtrip_as_strings() {
        // A definition written against another language survives
        // deserialization (so it can be reported) and serializes back to the
        // same plain string.
        let language = ExpressionLanguage::Unsupported("http://example.org/EL".to_owned());
        let json = serde_json::to_string(&language).unwrap();
        assert_eq!(json, "\"http://example.org/EL\"");
        let back: ExpressionLanguage = serde_json::from_str(&json).unwrap();
        assert_eq!(back, language);
        assert_eq!(back.to_string(), "http://example.org/EL");
    }

    #[test]
    fn parse_rejects_unsupported_languages() {
        let error = Expression::parse(ExpressionLanguage::Unsupported("Java".to_owned()), "x > 0")
            .unwrap_err();
        assert!(matches!(
            error,
            ExpressionError::UnsupportedLanguage { ref language } if *language
                == ExpressionLanguage::Unsupported("Java".to_owned())
        ));
    }

    #[test]
    fn evaluation_rejects_unsupported_languages() {
        // A deserialized expression (no AST) with a non-FEEL language is
        // rejected at evaluation instead of being silently parsed as FEEL.
        let expression: Expression = serde_json::from_value(json!({
            "language": "Javascript",
            "source": "1 + 1"
        }))
        .unwrap();
        let scope = scope();
        let error = expression.evaluate_bool(&scope).unwrap_err();
        assert!(matches!(
            error,
            ExpressionError::UnsupportedLanguage { ref language }
                if *language == ExpressionLanguage::Unsupported("Javascript".to_owned())
        ));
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
    fn evaluate_condition_reads_null_as_false() {
        let scope = feel_scope_from_json(&json!({ "flags": {}, "data": { "note": "y" } })).unwrap();
        for source in [
            "flags.mode = \"x\"",
            "data.score > 5",
            "missing_entry",
            "null",
        ] {
            let expr = Expression::parse(ExpressionLanguage::Feel, source).unwrap();
            assert!(!expr.evaluate_condition(&scope).unwrap(), "{source}");
        }
        let truthy = Expression::parse(ExpressionLanguage::Feel, "data.note = \"y\"").unwrap();
        assert!(truthy.evaluate_condition(&scope).unwrap());
        // A non-boolean, non-null result is still an error.
        let text = Expression::parse(ExpressionLanguage::Feel, "data.note").unwrap();
        assert!(matches!(
            text.evaluate_condition(&scope).unwrap_err(),
            ExpressionError::NotBoolean { .. }
        ));
        // An unsupported language is still an error.
        let other = Expression {
            language: ExpressionLanguage::Unsupported("xpath".to_owned()),
            source: "true()".to_owned(),
            ast: None,
        };
        assert!(matches!(
            other.evaluate_condition(&scope).unwrap_err(),
            ExpressionError::UnsupportedLanguage { .. }
        ));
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
