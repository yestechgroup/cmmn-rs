//! Event listener definitions (CMMN 1.1 §5.4.2).
//!
//! CMMN 1.1 splits event listeners into `TimerEventListener` (§5.4.2.1,
//! Table 5.19) and `UserEventListener` (§5.4.2.2, Table 5.22). A plan item
//! whose definition is an event listener must not carry entry or exit
//! criteria (Table 5.24) and must not carry behavior rules (Table 5.55);
//! `CaseDefinition::validate` enforces both.

/// Definition of an event listener plan item.
///
/// Event listener instances follow the four-state lifecycle of
/// Table 8.11 (`Available`/`Suspended`/`Completed`/`Terminated`); the
/// listener fires via the `occur` transition — a timer elapsing or a case
/// worker raising a user event.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum EventListenerDefinition {
    /// A user event listener (§5.4.2.2): triggered when a case worker raises
    /// the event (`occur`, `cmmn-engine`'s `UserEvent` action).
    User,
    /// A timer event listener (§5.4.2.1): triggered when its ISO-8601
    /// duration elapses (`occur`, `cmmn-engine`'s `TimerFired` action).
    Timer {
        /// The timer's ISO-8601 duration string, e.g. `PT1H30M`, parsed by
        /// [`crate::duration::parse_iso8601_duration`] at engine
        /// construction (invalid durations fail there, like bad FEEL does).
        ///
        /// M2c model deviation (documented in DESIGN.md): the spec's
        /// `timerExpression` is an optional *expression* over ISO-8601 date,
        /// time, duration, or interval values. This IR stores a literal
        /// duration only; date/interval expressions and the `timerStart`
        /// start triggers (Tables 5.19–5.21) are deferred. A `Timer` must
        /// carry a duration — enforced by
        /// [`crate::definition::DefinitionError::TimerDurationMissing`]
        /// during validation.
        duration_iso: Option<String>,
    },
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn user_listener_serializes_as_string() {
        let json = serde_json::to_string(&EventListenerDefinition::User).unwrap();
        assert_eq!(json, "\"User\"");
        let back: EventListenerDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(back, EventListenerDefinition::User);
    }

    #[test]
    fn timer_listener_roundtrips_through_json() {
        let timer = EventListenerDefinition::Timer {
            duration_iso: Some("PT1H30M".to_owned()),
        };
        let json = serde_json::to_string(&timer).unwrap();
        assert_eq!(json, r#"{"Timer":{"duration_iso":"PT1H30M"}}"#);
        let back: EventListenerDefinition = serde_json::from_str(&json).unwrap();
        assert_eq!(back, timer);
    }
}
