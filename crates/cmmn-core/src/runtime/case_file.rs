//! Runtime case file: item instances and their guarded transitions.

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde_json::Value;

use crate::definition::CaseFileItemTransition;
use crate::ids::{CaseFileItemId, CaseFileItemInstanceId};
use crate::runtime::TransitionError;
use crate::runtime::state::CaseFileItemState;

/// The case file of a running case: its case file item instances, keyed by
/// case file item definition. One instance per definition in M1; the instance
/// carries its own [`CaseFileItemInstanceId`] for event references.
#[derive(Debug, Clone, PartialEq, Default, serde::Serialize, serde::Deserialize)]
pub struct CaseFile {
    /// All case file item instances, keyed by case file item definition.
    pub items: IndexMap<CaseFileItemId, CaseFileItemInstance>,
}

impl CaseFile {
    /// An empty case file.
    pub fn new() -> Self {
        Self::default()
    }

    /// Instantiates (not yet creates) the item for `definition_id`: the
    /// instance record exists but is in the spec's Ø state until a `Create`
    /// transition is applied.
    pub fn instantiate(&mut self, definition_id: CaseFileItemId, at: DateTime<Utc>) {
        let mut allocator = crate::ids::UuidAllocator;
        self.instantiate_with(definition_id, at, &mut allocator);
    }

    /// [`CaseFile::instantiate`] with an injected [`crate::ids::IdAllocator`] for the
    /// instance id (deterministic runs, see
    /// [`crate::ids::IdAllocator`]).
    pub fn instantiate_with(
        &mut self,
        definition_id: CaseFileItemId,
        at: DateTime<Utc>,
        allocator: &mut dyn crate::ids::IdAllocator,
    ) {
        let instance = CaseFileItemInstance::new(
            CaseFileItemInstanceId::new(allocator.new_id()),
            definition_id.clone(),
            at,
        );
        self.items.insert(definition_id, instance);
    }

    /// The instance of `definition_id`, if the definition is instantiated.
    pub fn item(&self, definition_id: &CaseFileItemId) -> Option<&CaseFileItemInstance> {
        self.items.get(definition_id)
    }

    /// Mutable access for [`CaseFileItemInstance::apply_transition`] callers.
    pub fn item_mut(
        &mut self,
        definition_id: &CaseFileItemId,
    ) -> Option<&mut CaseFileItemInstance> {
        self.items.get_mut(definition_id)
    }
}

/// A runtime instance of a case file item.
///
/// Content is a single JSON `value`. For multi-multiplicity items the value is
/// a JSON array. The item's lifecycle is derivable from its transition log:
/// an empty log is the spec's Ø ("not yet created"), a trailing `Delete` means
/// `Discarded`, anything else means `Available` (§8.3, Table 8.1).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CaseFileItemInstance {
    /// Unique identifier of this instance within its case.
    pub id: CaseFileItemInstanceId,
    /// The case file item definition this instantiates.
    pub definition_id: CaseFileItemId,
    /// The item content; a JSON array for multi-multiplicity items.
    pub value: Option<Value>,
    /// The applied transitions with their timestamps.
    pub transitions: Vec<(CaseFileItemTransition, DateTime<Utc>)>,
    /// When the instance record was instantiated (before `Create`).
    pub created_at: DateTime<Utc>,
}

impl CaseFileItemInstance {
    /// Instantiates the record in the Ø state (not yet created).
    pub fn new(
        id: CaseFileItemInstanceId,
        definition_id: CaseFileItemId,
        at: DateTime<Utc>,
    ) -> Self {
        Self {
            id,
            definition_id,
            value: None,
            transitions: Vec::new(),
            created_at: at,
        }
    }

    /// The current state; `None` is the spec's Ø ("not yet created").
    pub fn state(&self) -> Option<CaseFileItemState> {
        match self.transitions.last() {
            None => None,
            Some((CaseFileItemTransition::Delete, _)) => Some(CaseFileItemState::Discarded),
            Some(_) => Some(CaseFileItemState::Available),
        }
    }

    /// Whether the item has undergone `create`.
    pub fn is_created(&self) -> bool {
        !self.transitions.is_empty()
    }

    /// Applies a guarded case file item transition (§8.3, Tables 8.1/8.2).
    ///
    /// Semantics per transition:
    /// - `Create`: the item must be in Ø and `value` is required; sets it.
    /// - `Update` / `Replace`: the item must be `Available`; `value` is
    ///   required and replaces the content. Both replace wholesale — the
    ///   distinction is observable only to sentries.
    /// - `Delete`: the item must be `Available`; clears the content and moves
    ///   the item to the terminal `Discarded` state (no further transitions).
    /// - `AddChild` / `AddReference`: the item must be `Available`; `value` is
    ///   required and is appended to the JSON array content; null or absent
    ///   content is treated as an empty array. The runtime stores one JSON
    ///   value per item, so both transitions share this array-append behavior
    ///   until a structured child/targetRefs model exists.
    /// - `RemoveChild` / `RemoveReference`: the item must be `Available`;
    ///   `value` is required and its first JSON-equal element is removed from
    ///   the array content.
    pub fn apply_transition(
        &mut self,
        transition: CaseFileItemTransition,
        value: Option<Value>,
        at: DateTime<Utc>,
    ) -> Result<(), TransitionError> {
        let item = self.definition_id.to_string();
        match transition {
            CaseFileItemTransition::Create => {
                if self.is_created() {
                    return Err(TransitionError::CaseFileAlreadyCreated { item });
                }
                self.value = Some(self.required_value(transition, value)?);
            }
            CaseFileItemTransition::Update | CaseFileItemTransition::Replace => {
                self.require_available()?;
                self.value = Some(self.required_value(transition, value)?);
            }
            CaseFileItemTransition::Delete => {
                self.require_available()?;
                self.value = None;
            }
            CaseFileItemTransition::AddChild | CaseFileItemTransition::AddReference => {
                self.require_available()?;
                let new = self.required_value(transition, value)?;
                match &mut self.value {
                    Some(Value::Array(array)) => array.push(new),
                    Some(Value::Null) | None => self.value = Some(Value::Array(vec![new])),
                    Some(_) => return Err(TransitionError::CaseFileValueNotArray { item }),
                }
            }
            CaseFileItemTransition::RemoveChild | CaseFileItemTransition::RemoveReference => {
                self.require_available()?;
                let removed = self.required_value(transition, value)?;
                let Some(Value::Array(array)) = &mut self.value else {
                    return Err(TransitionError::CaseFileValueNotArray { item });
                };
                let position = match array.iter().position(|element| *element == removed) {
                    Some(position) => position,
                    None => return Err(TransitionError::CaseFileElementNotFound { item }),
                };
                array.remove(position);
            }
        }
        self.transitions.push((transition, at));
        Ok(())
    }

    fn required_value(
        &self,
        transition: CaseFileItemTransition,
        value: Option<Value>,
    ) -> Result<Value, TransitionError> {
        value.ok_or_else(|| TransitionError::MissingValue {
            transition: format!("{transition:?}"),
        })
    }

    fn require_available(&self) -> Result<(), TransitionError> {
        match self.state() {
            None => Err(TransitionError::CaseFileNotCreated {
                item: self.definition_id.to_string(),
            }),
            Some(CaseFileItemState::Discarded) => Err(TransitionError::CaseFileDiscarded {
                item: self.definition_id.to_string(),
            }),
            Some(CaseFileItemState::Available) => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn t(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 5, 10, minute, 0).unwrap()
    }

    fn item() -> CaseFileItemInstance {
        CaseFileItemInstance::new(
            CaseFileItemInstanceId::new("cfi_inst_1"),
            CaseFileItemId::new("cfi_1"),
            t(0),
        )
    }

    #[test]
    fn create_update_replace_delete_lifecycle() {
        let mut instance = item();
        assert_eq!(instance.state(), None);
        instance
            .apply_transition(
                CaseFileItemTransition::Create,
                Some(json!({"status": "new"})),
                t(1),
            )
            .unwrap();
        assert_eq!(instance.state(), Some(CaseFileItemState::Available));
        instance
            .apply_transition(
                CaseFileItemTransition::Update,
                Some(json!({"status": "draft"})),
                t(2),
            )
            .unwrap();
        assert_eq!(instance.value, Some(json!({"status": "draft"})));
        instance
            .apply_transition(
                CaseFileItemTransition::Replace,
                Some(json!({"status": "final"})),
                t(3),
            )
            .unwrap();
        assert_eq!(instance.value, Some(json!({"status": "final"})));
        instance
            .apply_transition(CaseFileItemTransition::Delete, None, t(4))
            .unwrap();
        assert_eq!(instance.state(), Some(CaseFileItemState::Discarded));
        assert_eq!(instance.value, None);
        assert_eq!(instance.transitions.len(), 4);
    }

    #[test]
    fn create_update_and_replace_require_a_value() {
        for transition in [
            CaseFileItemTransition::Create,
            CaseFileItemTransition::Update,
            CaseFileItemTransition::Replace,
            CaseFileItemTransition::AddChild,
        ] {
            let mut instance = item();
            if transition != CaseFileItemTransition::Create {
                instance
                    .apply_transition(CaseFileItemTransition::Create, Some(json!([1])), t(1))
                    .unwrap();
            }
            let err = instance
                .apply_transition(transition, None, t(2))
                .unwrap_err();
            assert!(matches!(err, TransitionError::MissingValue { .. }));
        }
    }

    #[test]
    fn updating_before_create_fails() {
        let mut instance = item();
        let err = instance
            .apply_transition(CaseFileItemTransition::Update, Some(json!(1)), t(1))
            .unwrap_err();
        assert!(matches!(err, TransitionError::CaseFileNotCreated { .. }));
    }

    #[test]
    fn double_create_fails() {
        let mut instance = item();
        instance
            .apply_transition(CaseFileItemTransition::Create, Some(json!(1)), t(1))
            .unwrap();
        let err = instance
            .apply_transition(CaseFileItemTransition::Create, Some(json!(2)), t(2))
            .unwrap_err();
        assert!(matches!(
            err,
            TransitionError::CaseFileAlreadyCreated { .. }
        ));
    }

    #[test]
    fn everything_after_delete_fails() {
        let mut instance = item();
        instance
            .apply_transition(CaseFileItemTransition::Create, Some(json!(1)), t(1))
            .unwrap();
        instance
            .apply_transition(CaseFileItemTransition::Delete, None, t(2))
            .unwrap();
        for transition in [
            CaseFileItemTransition::Update,
            CaseFileItemTransition::Replace,
            CaseFileItemTransition::Delete,
            CaseFileItemTransition::AddChild,
            CaseFileItemTransition::RemoveChild,
            CaseFileItemTransition::AddReference,
            CaseFileItemTransition::RemoveReference,
        ] {
            let err = instance
                .apply_transition(transition, Some(json!(1)), t(3))
                .unwrap_err();
            assert!(matches!(err, TransitionError::CaseFileDiscarded { .. }));
        }
        // Re-creating the terminal item is also rejected.
        let err = instance
            .apply_transition(CaseFileItemTransition::Create, Some(json!(1)), t(3))
            .unwrap_err();
        assert!(matches!(
            err,
            TransitionError::CaseFileAlreadyCreated { .. }
        ));
    }

    #[test]
    fn add_child_appends_and_remove_child_removes_first_match() {
        let mut instance = item();
        instance
            .apply_transition(CaseFileItemTransition::Create, Some(json!([])), t(1))
            .unwrap();
        instance
            .apply_transition(CaseFileItemTransition::AddChild, Some(json!("a")), t(2))
            .unwrap();
        instance
            .apply_transition(CaseFileItemTransition::AddChild, Some(json!("b")), t(3))
            .unwrap();
        instance
            .apply_transition(CaseFileItemTransition::AddChild, Some(json!("a")), t(4))
            .unwrap();
        assert_eq!(instance.value, Some(json!(["a", "b", "a"])));
        instance
            .apply_transition(CaseFileItemTransition::RemoveChild, Some(json!("a")), t(5))
            .unwrap();
        assert_eq!(instance.value, Some(json!(["b", "a"])));
    }

    #[test]
    fn add_child_to_empty_content_initializes_array() {
        let mut instance = item();
        instance
            .apply_transition(CaseFileItemTransition::Create, Some(json!(null)), t(1))
            .unwrap();
        instance
            .apply_transition(CaseFileItemTransition::AddChild, Some(json!(42)), t(2))
            .unwrap();
        assert_eq!(instance.value, Some(json!([42])));
    }

    #[test]
    fn add_child_to_scalar_and_remove_missing_child_fail() {
        let mut instance = item();
        instance
            .apply_transition(CaseFileItemTransition::Create, Some(json!({"x": 1})), t(1))
            .unwrap();
        let err = instance
            .apply_transition(CaseFileItemTransition::AddChild, Some(json!(1)), t(2))
            .unwrap_err();
        assert!(matches!(err, TransitionError::CaseFileValueNotArray { .. }));

        let mut instance = item();
        instance
            .apply_transition(CaseFileItemTransition::Create, Some(json!([1, 2])), t(1))
            .unwrap();
        let err = instance
            .apply_transition(CaseFileItemTransition::RemoveChild, Some(json!(99)), t(2))
            .unwrap_err();
        assert!(matches!(
            err,
            TransitionError::CaseFileElementNotFound { .. }
        ));
    }

    #[test]
    fn add_and_remove_reference_share_the_array_semantics() {
        let mut instance = item();
        instance
            .apply_transition(CaseFileItemTransition::Create, Some(json!([])), t(1))
            .unwrap();
        instance
            .apply_transition(
                CaseFileItemTransition::AddReference,
                Some(json!({"ref": 1})),
                t(2),
            )
            .unwrap();
        instance
            .apply_transition(
                CaseFileItemTransition::AddReference,
                Some(json!({"ref": 2})),
                t(3),
            )
            .unwrap();
        assert_eq!(instance.value, Some(json!([{"ref": 1}, {"ref": 2}])));
        instance
            .apply_transition(
                CaseFileItemTransition::RemoveReference,
                Some(json!({"ref": 1})),
                t(4),
            )
            .unwrap();
        assert_eq!(instance.value, Some(json!([{"ref": 2}])));
    }

    #[test]
    fn transitions_log_roundtrips_through_json() {
        let mut instance = item();
        instance
            .apply_transition(CaseFileItemTransition::Create, Some(json!({"a": 1})), t(1))
            .unwrap();
        let json = serde_json::to_string(&instance).unwrap();
        let back: CaseFileItemInstance = serde_json::from_str(&json).unwrap();
        assert_eq!(back, instance);
    }
}
