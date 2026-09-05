//! Event listener definitions.

/// Definition of an event listener plan item.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum EventListenerDefinition {
    /// A user event listener, triggered externally by a user event "occur".
    User,
    /// A timer event listener, triggered after an ISO-8601 duration.
    Timer {
        /// ISO-8601 duration string, e.g. `PT1H30M`.
        duration_iso: Option<String>,
    },
}

#[cfg(test)]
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
