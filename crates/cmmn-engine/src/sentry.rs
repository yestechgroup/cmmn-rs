//! Sentry if-part firing decisions through a restingstate `GuardRegistry`.
//!
//! The engine decides a satisfied, armed, unconsumed criterion's firing by
//! evaluating its sentry's if-part against the case file. That decision
//! rides restingstate's **fallible** guard channel ([`GuardRegistry::evaluate_fallible`])
//! instead of a direct [`crate::scope::evaluate_expression`] call: one
//! fallible guard per if-part-bearing sentry, named `sentry:<id>`, holds the
//! parsed [`Expression`] and evaluates it against the case-file JSON context
//! handed to it on every call.
//!
//! **Null is FALSE.** An if-part whose FEEL result is null — typically a
//! path into case file data that does not exist yet (`flags.mode` before
//! `flags` holds a `mode`) — evaluates FALSE ([`Expression::evaluate_condition`]), following
//! FEEL's "non-true is false" reading of conditions. A FALSE if-part
//! persists accumulation for re-evaluation (§8.2.1), so the criterion can
//! still fire once the data arrives.
//!
//! The guard model is fallible so that a *genuine* evaluation failure — a
//! non-boolean, non-null result, a runtime parse failure, an unsupported
//! language, or a case-file → FEEL conversion failure — stays an error: it
//! surfaces as a [`GuardError`] whose source is downcast back to the
//! original [`ExpressionError`] and wrapped as [`EngineError::Expression`],
//! aborting the apply unconsumed. Accumulation and one-shot consumption stay
//! in [`crate::run_state::RunState`]; only the condition-evaluation seam
//! lives here.

use cmmn_core::expression::{Expression, ExpressionError, feel_scope_from_json};
use cmmn_core::ids::SentryId;
use indexmap::IndexMap;
use restingstate_core::guards::{GuardError, GuardImpl, GuardRegistry};

use crate::error::EngineError;

/// The restingstate guard name registered for a sentry's if-part:
/// `sentry:<id>`. Condition-less sentries have no registered guard and
/// default to TRUE (`evaluate_fallible` on a missing name → `Ok(true)`).
pub(crate) fn if_part_guard_name(sentry_id: &SentryId) -> String {
    format!("sentry:{sentry_id}")
}

/// A fallible guard named `sentry:<id>` evaluating `expression` (a sentry
/// if-part) against the case-file JSON restingstate passes as its `context`.
///
/// The truth value follows [`Expression::evaluate_condition`] (FEEL null →
/// FALSE). A genuine
/// evaluation error — and a case-file→FEEL-scope conversion error — is boxed
/// and returned as `Err`, so the registry propagates it as a [`GuardError`]
/// that [`map_guard_error`] recovers into an [`EngineError::Expression`]: such
/// an error aborts the apply, never reads as FALSE. The guard closure
/// captures only the immutable `Expression`; the case file reaches it via
/// the per-call `context` argument.
pub(crate) fn if_part_guard(sentry_id: &SentryId, expression: &Expression) -> GuardImpl {
    let expression = expression.clone();
    let name = if_part_guard_name(sentry_id);
    GuardImpl::new_fallible(name, move |context, _event| {
        let scope = feel_scope_from_json(context).map_err(|err| {
            Box::new(ExpressionError::DataConversion {
                message: err.to_string(),
            }) as Box<dyn std::error::Error + Send + Sync>
        })?;
        expression
            .evaluate_condition(&scope)
            .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
    })
}

/// A [`GuardRegistry`] holding one fallible if-part guard per
/// if-part-bearing sentry of `if_parts` (the canonical store of which
/// sentries have if-parts). Sentries absent from `if_parts` are
/// condition-less: no guard is registered and `evaluate_fallible` defaults
/// them to TRUE.
///
/// The registry is built **per apply** (next to `RunState::replay`), not
/// stored on [`crate::CaseEngine`]: [`GuardRegistry`] is neither `Clone` nor
/// `Debug`, so it cannot live on a `Debug + Clone` engine, and a fresh
/// registry can never outlive the case state it guards. The closures capture
/// only the immutable `Expression`s, so per-apply construction is about
/// ownership and freshness of the guard set, not case data.
pub(crate) fn build_if_part_registry(if_parts: &IndexMap<SentryId, Expression>) -> GuardRegistry {
    let mut registry = GuardRegistry::new();
    for (sentry_id, expression) in if_parts {
        registry.register(if_part_guard(sentry_id, expression));
    }
    registry
}

/// Maps a restingstate [`GuardError`] from an if-part evaluation into the
/// engine's error type.
///
/// The source is downcast to the original [`ExpressionError`] (preserving it
/// exactly, since [`GuardError`] is Debug-only and [`EngineError`] derives
/// `Clone + PartialEq` and so cannot store one) and wrapped as
/// [`EngineError::Expression`]. A source that is not an [`ExpressionError`]
/// — unreachable for [`if_part_guard`]s, whose only failure is FEEL — falls
/// back to a best-effort `ExpressionError::Evaluation` carrying the guard
/// name and the formatted [`GuardError`], so every guard failure still
/// aborts the apply as [`EngineError::Expression`].
pub(crate) fn map_guard_error(error: &GuardError) -> EngineError {
    if let Some(expression_error) = error.source.downcast_ref::<ExpressionError>() {
        EngineError::Expression(expression_error.clone())
    } else {
        EngineError::Expression(ExpressionError::Evaluation {
            expression: error.guard_name.clone(),
            message: error.to_string(),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use cmmn_core::expression::ExpressionLanguage;
    use serde_json::{Value, json};

    fn parse(source: &str) -> Expression {
        Expression::parse(ExpressionLanguage::Feel, source).unwrap()
    }

    #[test]
    fn if_part_guard_true_false_and_missing_default() {
        let mut registry = GuardRegistry::new();
        registry.register(if_part_guard(
            &SentryId::new("s"),
            &parse("data.amount > 100"),
        ));

        // Ok(true) when the if-part holds.
        let ctx = json!({ "data": { "amount": 200 } });
        assert!(
            registry
                .evaluate_fallible(&if_part_guard_name(&SentryId::new("s")), &ctx, &Value::Null)
                .unwrap()
        );

        // Ok(false) — a boolean FALSE, distinct from an error.
        let ctx = json!({ "data": { "amount": 50 } });
        assert!(
            !registry
                .evaluate_fallible(&if_part_guard_name(&SentryId::new("s")), &ctx, &Value::Null)
                .unwrap()
        );

        // Missing guard defaults to Ok(true) — condition-less sentries (no
        // entry in `if_parts`, no registered guard) fire unconditionally.
        assert!(
            registry
                .evaluate_fallible("sentry:no-if-part", &ctx, &Value::Null)
                .unwrap()
        );
    }

    #[test]
    fn if_part_guard_reads_a_missing_path_as_false() {
        let mut registry = GuardRegistry::new();
        let sentry = SentryId::new("s");
        registry.register(if_part_guard(&sentry, &parse("flags.mode = \"x\"")));
        // `flags` exists (uncreated case file items surface as empty
        // objects) but has no `mode` yet: FEEL null → FALSE, not an error.
        let ctx = json!({ "flags": {} });
        assert!(
            !registry
                .evaluate_fallible(&if_part_guard_name(&sentry), &ctx, &Value::Null)
                .unwrap()
        );
        let ctx = json!({ "flags": { "mode": "x" } });
        assert!(
            registry
                .evaluate_fallible(&if_part_guard_name(&sentry), &ctx, &Value::Null)
                .unwrap()
        );
    }

    #[test]
    fn if_part_guard_error_propagates_not_false() {
        let mut registry = GuardRegistry::new();
        let expression = parse("data.note");
        let sentry = SentryId::new("s");
        registry.register(if_part_guard(&sentry, &expression));
        let ctx = json!({ "data": { "note": "y" } });

        let result = registry.evaluate_fallible(&if_part_guard_name(&sentry), &ctx, &Value::Null);
        assert!(result.is_err(), "a FEEL error must not collapse into FALSE");
        let error = result.unwrap_err();
        assert_eq!(error.guard_name, "sentry:s");

        // The downcast recovers exactly the error a direct condition
        // evaluation produces for the same data.
        let scope = feel_scope_from_json(&ctx).unwrap();
        let direct = expression.evaluate_condition(&scope).unwrap_err();
        let recovered = error.source.downcast_ref::<ExpressionError>().unwrap();
        assert_eq!(recovered, &direct);
    }

    #[test]
    fn map_guard_error_preserves_the_expression_error() {
        let mut registry = GuardRegistry::new();
        let expression = parse("data.note");
        let sentry = SentryId::new("s");
        registry.register(if_part_guard(&sentry, &expression));
        let ctx = json!({ "data": { "note": "y" } });

        let direct = {
            let scope = feel_scope_from_json(&ctx).unwrap();
            expression.evaluate_condition(&scope).unwrap_err()
        };
        assert!(matches!(direct, ExpressionError::NotBoolean { .. }));

        let guard_error = registry
            .evaluate_fallible(&if_part_guard_name(&sentry), &ctx, &Value::Null)
            .unwrap_err();
        let engine_error = map_guard_error(&guard_error);

        // The pinned engine test asserts `EngineError::Expression(_)`; the
        // mapping keeps producing that variant with the SAME inner error.
        assert!(matches!(engine_error, EngineError::Expression(_)));
        assert_eq!(engine_error, EngineError::Expression(direct));

        // A non-FEEL source (no downcastable ExpressionError) degrades into a
        // best-effort Evaluation message — still EngineError::Expression.
        let mut registry = GuardRegistry::new();
        registry.register(GuardImpl::new_fallible("sentry:s", |_, _| {
            Err("boom".into())
        }));
        let guard_error = registry
            .evaluate_fallible("sentry:s", &Value::Null, &Value::Null)
            .unwrap_err();
        assert!(matches!(
            map_guard_error(&guard_error),
            EngineError::Expression(_)
        ));
    }

    #[test]
    fn build_if_part_registry_registers_one_guard_per_if_part() {
        let mut if_parts = IndexMap::new();
        if_parts.insert(SentryId::new("a"), parse("data.x > 0"));
        if_parts.insert(SentryId::new("b"), parse("data.y > 0"));
        let registry = build_if_part_registry(&if_parts);

        // Both if-part-bearing sentries have a registered guard; an
        // unregistered (condition-less) sentry defaults to TRUE.
        let ctx = json!({ "data": { "x": 1, "y": 1 } });
        assert!(
            registry
                .evaluate_fallible("sentry:a", &ctx, &Value::Null)
                .unwrap()
        );
        assert!(
            registry
                .evaluate_fallible("sentry:b", &ctx, &Value::Null)
                .unwrap()
        );
        assert!(
            registry
                .evaluate_fallible("sentry:c", &ctx, &Value::Null)
                .unwrap()
        );
    }
}
