//! Case-file → FEEL scope projection for plan item rule conditions,
//! applicability gates, and the context JSON handed to the sentry if-part
//! guards (see `crate::sentry`).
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

/// The case file of `case` as one JSON object (the restingstate `context`
/// for the sentry if-part guards, and the input to [`evaluate_expression`]).
///
/// Every case file item is a key under both its definition id and its name;
/// children are merged into parent objects by [`item_node`]. This is the
/// JSON handed to a restingstate fallible guard on every firing decision, so
/// it must be built at evaluation time — never hoisted — to keep mid-scan
/// case file updates visible.
pub(crate) fn case_file_scope_json(model: &CaseDefinition, case: &CaseInstance) -> Value {
    let mut root = serde_json::Map::new();
    for id in model.case_file_model.items.keys() {
        let node = item_node(model, case, id);
        root.insert(id.to_string(), node.clone());
        if let Some(definition) = model.case_file_model.items.get(id) {
            root.insert(definition.name.clone(), node);
        }
    }
    Value::Object(root)
}

/// Evaluates a boolean expression (a plan item rule condition or an
/// applicability-gate condition) against the case file of `case`. The sentry
/// if-part firing decision uses the same JSON via the restingstate fallible
/// guards instead (see `crate::sentry`).
pub(crate) fn evaluate_expression(
    model: &CaseDefinition,
    case: &CaseInstance,
    expression: &Expression,
) -> Result<bool, EngineError> {
    let scope = feel_scope_from_json(&case_file_scope_json(model, case)).map_err(|err| {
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
