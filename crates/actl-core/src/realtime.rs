//! Local realtime agent session protocol.
//!
//! This module only defines the ordered event envelope. Transport, audio/video
//! capture, and model-specific function-call handling stay outside actl-core.

use serde::{Deserialize, Serialize};

pub const REALTIME_EVENT_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RealtimeSource {
    User,
    Model,
    Actl,
    Runtime,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RealtimeEventKind {
    UserInput,
    ScreenUpdate,
    Observation,
    ToolCall,
    ActionStarted,
    ActionResult,
    VerificationResult,
    NeedsReview,
    UserInterrupted,
    SessionPaused,
    SessionStopped,
    Error,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RealtimeEvent {
    pub schema_version: u32,
    pub session_id: String,
    pub seq: u64,
    pub source: RealtimeSource,
    pub kind: RealtimeEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_generation: Option<u64>,
    pub payload: serde_json::Value,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RealtimeSession {
    session_id: String,
    next_seq: u64,
    stop_generation: u64,
}

impl RealtimeSession {
    pub fn new(session_id: impl Into<String>) -> Result<Self, &'static str> {
        let session = Self {
            session_id: session_id.into(),
            next_seq: 1,
            stop_generation: 0,
        };
        session.validate_session_id()?;
        Ok(session)
    }

    pub fn stop_generation(&self) -> u64 {
        self.stop_generation
    }

    pub fn action_allowed(&self, action_generation: u64) -> bool {
        action_generation == self.stop_generation
    }

    pub fn emit(
        &mut self,
        source: RealtimeSource,
        kind: RealtimeEventKind,
        payload: serde_json::Value,
    ) -> RealtimeEvent {
        let event = RealtimeEvent {
            schema_version: REALTIME_EVENT_SCHEMA_VERSION,
            session_id: self.session_id.clone(),
            seq: self.next_seq,
            source,
            kind,
            stop_generation: Some(self.stop_generation),
            payload,
        };
        self.next_seq = self.next_seq.saturating_add(1);
        event
    }

    pub fn interrupt(
        &mut self,
        source: RealtimeSource,
        payload: serde_json::Value,
    ) -> RealtimeEvent {
        self.stop_generation = self.stop_generation.saturating_add(1);
        self.emit(source, RealtimeEventKind::UserInterrupted, payload)
    }

    pub fn stop(&mut self, source: RealtimeSource, payload: serde_json::Value) -> RealtimeEvent {
        self.stop_generation = self.stop_generation.saturating_add(1);
        self.emit(source, RealtimeEventKind::SessionStopped, payload)
    }

    fn validate_session_id(&self) -> Result<(), &'static str> {
        if self.session_id.is_empty()
            || self.session_id.len() > 96
            || !self
                .session_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("invalid realtime session id");
        }
        Ok(())
    }
}

impl RealtimeEvent {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != REALTIME_EVENT_SCHEMA_VERSION {
            return Err("unsupported realtime event schema version");
        }
        if self.session_id.is_empty()
            || self.session_id.len() > 96
            || !self
                .session_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err("invalid realtime session id");
        }
        if self.seq == 0 {
            return Err("realtime event seq must be positive");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(seq: u64) -> RealtimeEvent {
        RealtimeEvent {
            schema_version: REALTIME_EVENT_SCHEMA_VERSION,
            session_id: "session-1".into(),
            seq,
            source: RealtimeSource::User,
            kind: RealtimeEventKind::UserInput,
            stop_generation: None,
            payload: serde_json::json!({"text": "继续"}),
        }
    }

    #[test]
    fn event_round_trips_with_ordering_fields() {
        let value = serde_json::to_value(event(2)).expect("serialize event");
        assert_eq!(value["seq"], 2);
        assert_eq!(value["kind"], "user_input");
        let decoded: RealtimeEvent = serde_json::from_value(value).expect("decode event");
        assert_eq!(decoded, event(2));
    }

    #[test]
    fn validation_rejects_zero_seq_and_bad_session_id() {
        let mut invalid = event(0);
        assert_eq!(
            invalid.validate(),
            Err("realtime event seq must be positive")
        );
        invalid.seq = 1;
        invalid.session_id = "bad/session".into();
        assert_eq!(invalid.validate(), Err("invalid realtime session id"));
    }

    #[test]
    fn validation_accepts_control_event_with_stop_generation() {
        let mut value = event(3);
        value.kind = RealtimeEventKind::UserInterrupted;
        value.stop_generation = Some(7);
        assert_eq!(value.validate(), Ok(()));
    }

    #[test]
    fn session_sequences_events_and_invalidates_old_actions_after_interrupt() {
        let mut session = RealtimeSession::new("session-1").expect("session creates");
        let action = session.emit(
            RealtimeSource::Model,
            RealtimeEventKind::ToolCall,
            serde_json::json!({"tool": "snapshot"}),
        );
        assert_eq!(action.seq, 1);
        assert_eq!(action.stop_generation, Some(0));
        let interrupted = session.interrupt(
            RealtimeSource::User,
            serde_json::json!({"reason": "user_input"}),
        );
        assert_eq!(interrupted.seq, 2);
        assert_eq!(interrupted.stop_generation, Some(1));
        assert!(!session.action_allowed(0));
        assert!(session.action_allowed(1));
    }

    #[test]
    fn session_rejects_bad_id_before_transport_starts() {
        assert_eq!(
            RealtimeSession::new("session/with-slash"),
            Err("invalid realtime session id")
        );
    }
}
