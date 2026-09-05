//! Building a [`FeelScope`] from nested JSON data.
//!
//! JSON objects become FEEL contexts, arrays become lists, and
//! numbers/strings/booleans/nulls become the corresponding FEEL values,
//! so sentry conditions like `trustees > 0` or `risk.rating = "high"`
//! can be evaluated against case file data. The reverse conversion
//! ([`feel_value_to_json`]) turns an evaluated FEEL value back into JSON,
//! e.g. for parameter-mapping transformation results (M2d).

use std::str::FromStr;

use dsntk_feel::context::FeelContext;
use dsntk_feel::values::Value;
use dsntk_feel::{FeelNumber, FeelScope, Name};
use serde_json::Number as JsonNumber;
use thiserror::Error;

/// An error raised while converting JSON data into a FEEL scope.
#[derive(Debug, Clone, PartialEq, Error)]
pub enum ScopeError {
    /// The JSON value cannot be represented as a FEEL value.
    #[error("unsupported JSON value: {message}")]
    UnsupportedValue {
        /// Diagnostic describing the unsupported value.
        message: String,
    },
}

/// Builds a [`FeelScope`] from a JSON object; nested objects become nested contexts.
pub fn feel_scope_from_json(data: &serde_json::Value) -> Result<FeelScope, ScopeError> {
    let ctx = json_to_context(data)?;
    Ok(FeelScope::from(ctx))
}

/// Converts a JSON object into a FEEL context.
fn json_to_context(data: &serde_json::Value) -> Result<FeelContext, ScopeError> {
    match data {
        serde_json::Value::Object(map) => {
            let mut ctx = FeelContext::new();
            for (key, value) in map {
                ctx.set_entry(&Name::from(key.as_str()), json_to_feel_value(value)?);
            }
            Ok(ctx)
        }
        other => Err(ScopeError::UnsupportedValue {
            message: format!("expected a JSON object at the top level, found: {other}"),
        }),
    }
}

/// Converts a JSON value into a FEEL value.
fn json_to_feel_value(value: &serde_json::Value) -> Result<Value, ScopeError> {
    match value {
        serde_json::Value::Bool(flag) => Ok(Value::Boolean(*flag)),
        serde_json::Value::Number(number) => json_number_to_feel_number(number).map(Value::Number),
        serde_json::Value::String(text) => Ok(Value::String(text.clone())),
        serde_json::Value::Null => Ok(Value::Null(None)),
        serde_json::Value::Array(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(json_to_feel_value(item)?);
            }
            Ok(Value::List(values))
        }
        serde_json::Value::Object(map) => {
            let mut ctx = FeelContext::new();
            for (key, entry) in map {
                ctx.set_entry(&Name::from(key.as_str()), json_to_feel_value(entry)?);
            }
            Ok(Value::Context(ctx))
        }
    }
}

/// Converts a JSON number into a FEEL number.
fn json_number_to_feel_number(number: &JsonNumber) -> Result<FeelNumber, ScopeError> {
    if let Some(int) = number.as_i64() {
        return Ok(FeelNumber::from(int));
    }
    if let Some(uint) = number.as_u64() {
        return Ok(FeelNumber::from(uint));
    }
    FeelNumber::from_str(&number.to_string()).map_err(|err| ScopeError::UnsupportedValue {
        message: err.to_string(),
    })
}

/// Converts an evaluated FEEL value into the corresponding JSON value — the
/// inverse of the JSON→FEEL conversion above (used to round-trip parameter
/// mapping transformation results through the case file, M2d).
///
/// Booleans, numbers, strings, nulls, lists, and contexts map directly;
/// FEEL values without a JSON representation (dates, functions, ranges,
/// intervals, ...) are rejected as unsupported.
pub fn feel_value_to_json(value: &Value) -> Result<serde_json::Value, ScopeError> {
    let json = match value {
        Value::Boolean(flag) => serde_json::Value::Bool(*flag),
        Value::Number(number) => {
            let json_number = JsonNumber::from_str(&number.to_string()).map_err(|_| {
                ScopeError::UnsupportedValue {
                    message: format!("FEEL number cannot be represented as JSON: {number}"),
                }
            })?;
            serde_json::Value::Number(json_number)
        }
        Value::String(text) => serde_json::Value::String(text.clone()),
        Value::Null(None) => serde_json::Value::Null,
        Value::List(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(feel_value_to_json(item)?);
            }
            serde_json::Value::Array(values)
        }
        Value::Context(context) => {
            let mut map = serde_json::Map::new();
            for (name, entry) in context.get_entries() {
                map.insert(name.as_str().to_owned(), feel_value_to_json(entry)?);
            }
            serde_json::Value::Object(map)
        }
        other => {
            return Err(ScopeError::UnsupportedValue {
                message: format!("FEEL value has no JSON representation: {other}"),
            });
        }
    };
    Ok(json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expression::{Expression, ExpressionLanguage};
    use serde_json::json;

    #[test]
    fn nested_objects_become_nested_contexts() {
        let scope = feel_scope_from_json(&json!({ "risk": { "rating": "high" } })).unwrap();
        let rating = scope.search(&[Name::from("risk"), Name::from("rating")]);
        assert_eq!(rating, Some(Value::String("high".to_owned())));
    }

    #[test]
    fn arrays_become_lists() {
        let scope = feel_scope_from_json(&json!({ "tags": ["a", "b"] })).unwrap();
        let tags = scope.get_value(&Name::from("tags"));
        assert_eq!(
            tags,
            Some(Value::List(vec![
                Value::String("a".to_owned()),
                Value::String("b".to_owned())
            ]))
        );
    }

    #[test]
    fn null_becomes_null() {
        let scope = feel_scope_from_json(&json!({ "gone": null })).unwrap();
        assert_eq!(
            scope.get_value(&Name::from("gone")),
            Some(Value::Null(None))
        );
    }

    #[test]
    fn fractional_numbers_are_preserved() {
        let scope = feel_scope_from_json(&json!({ "ratio": 1.5 })).unwrap();
        assert_eq!(
            scope.get_value(&Name::from("ratio")),
            Some(Value::Number(FeelNumber::from_str("1.5").unwrap()))
        );
    }

    #[test]
    fn non_object_root_is_rejected() {
        let err = feel_scope_from_json(&json!("nope")).err().unwrap();
        assert!(matches!(err, ScopeError::UnsupportedValue { .. }));
    }

    #[test]
    fn feel_values_convert_back_to_json() {
        use serde_json::{Value as JsonValue, json};
        // The inverse of the scope conversion: booleans, numbers, strings,
        // nulls, lists, and contexts round-trip.
        for (feel, json) in [
            (Value::Boolean(true), json!(true)),
            (
                Value::Number(FeelNumber::from_str("42").unwrap()),
                json!(42),
            ),
            (Value::String("x".to_owned()), json!("x")),
            (Value::Null(None), json!(null)),
        ] {
            assert_eq!(feel_value_to_json(&feel).unwrap(), json);
        }
        let list = Value::List(vec![
            Value::Number(FeelNumber::from(1)),
            Value::Boolean(false),
        ]);
        assert_eq!(feel_value_to_json(&list).unwrap(), json!([1, false]));
        let mut context = FeelContext::new();
        context.set_entry(&Name::from("rating"), Value::String("high".to_owned()));
        let object = feel_value_to_json(&Value::Context(context)).unwrap();
        assert_eq!(
            object,
            JsonValue::Object(serde_json::Map::from_iter([(
                "rating".to_owned(),
                json!("high"),
            )]))
        );
    }

    #[test]
    fn values_without_json_representation_are_rejected() {
        use dsntk_feel::values::Value;
        use serde_json::json;
        let date = feel_scope_from_json(&json!({ "d": "2026-09-05" })).unwrap();
        let parsed = Expression::parse(ExpressionLanguage::Feel, "date(\"2026-09-05\")").unwrap();
        let Value::Date(date) = parsed.evaluate(&date).unwrap() else {
            panic!("expected a date value");
        };
        let err = feel_value_to_json(&Value::Date(date)).err().unwrap();
        assert!(matches!(err, ScopeError::UnsupportedValue { .. }));
    }
}
