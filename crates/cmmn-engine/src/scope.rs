//! Case-file → FEEL scope projection for sentry if-parts and plan item
//! rule conditions.
//!
//! Every case file item is exposed under both its definition id and its
//! human-readable name (e.g. `trustees` and `Trustees`), children are merged
//! into their parents' object values, and multi-multiplicity arrays pass
//! through unchanged, so conditions like `count(trustees) > 0` evaluate
//! against the update payloads applied by [`crate::CaseAction`].

use cmmn_core::definition::CaseDefinition;
use cmmn_core::expression::{Expression, ExpressionError, feel_scope_from_json};
use cmmn_core::ids::CaseFileItemId;
use cmmn_core::runtime::CaseInstance;
use serde_json::Value;

use crate::error::EngineError;

/// Evaluates a boolean expression (a sentry if-part or a plan item rule
/// condition) against the case file of `case`.
pub(crate) fn evaluate_expression(
    model: &CaseDefinition,
    case: &CaseInstance,
    expression: &Expression,
) -> Result<bool, EngineError> {
    let mut root = serde_json::Map::new();
    for id in model.case_file_model.items.keys() {
        let node = item_node(model, case, id);
        root.insert(id.to_string(), node.clone());
        if let Some(definition) = model.case_file_model.items.get(id) {
            root.insert(definition.name.clone(), node);
        }
    }
    let scope = feel_scope_from_json(&Value::Object(root)).map_err(|err| {
        EngineError::Expression(ExpressionError::DataConversion {
            message: err.to_string(),
        })
    })?;
    Ok(expression.evaluate_bool(&scope)?)
}

/// The JSON value exposed for one case file item: its content when scalar or
/// an array, otherwise an object merging its content with its children
/// (available under both id and name keys). Uncreated items surface as
/// objects holding only their children.
fn item_node(model: &CaseDefinition, case: &CaseInstance, id: &CaseFileItemId) -> Value {
    let Some(definition) = model.case_file_model.items.get(id) else {
        return Value::Null;
    };
    let value = case.case_file.item(id).and_then(|item| item.value.clone());
    let mut object = match value {
        Some(Value::Object(map)) => map,
        Some(scalar @ (Value::Array(_) | Value::String(_) | Value::Number(_) | Value::Bool(_))) => {
            return scalar;
        }
        _ => serde_json::Map::new(),
    };
    for child in &definition.children {
        let node = item_node(model, case, child);
        object.insert(child.to_string(), node.clone());
        if let Some(child_definition) = model.case_file_model.items.get(child) {
            object.insert(child_definition.name.clone(), node);
        }
    }
    Value::Object(object)
}
