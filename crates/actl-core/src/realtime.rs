//! Local realtime agent session protocol.
//!
//! This module only defines the ordered event envelope. Transport, audio/video
//! capture, and model-specific function-call handling stay outside actl-core.

use crate::state::{SignalPaths, unix_ms};
use serde::{Deserialize, Serialize};

pub const REALTIME_EVENT_SCHEMA_VERSION: u32 = 1;
pub const REALTIME_DISPLAY_SCHEMA_VERSION: u32 = 1;
pub const REALTIME_AUDIT_SCHEMA_VERSION: u32 = 2;
pub const REALTIME_TOOL_CALL_ENV: &str = "ACTL_REALTIME_TOOL_CALL";
pub const REALTIME_SESSION_ENV: &str = "ACTL_REALTIME_SESSION_ID";
pub const WINDOW_SESSION_ENV: &str = "ACTL_REALTIME_WINDOW_SESSION";

pub fn window_action_task(session: &str) -> String {
    format!("rt-window-{session}")
}

pub fn is_window_action(action: &str) -> bool {
    matches!(
        action,
        "launch"
            | "focus-window"
            | "close-window"
            | "resize-window"
            | "click"
            | "select"
            | "toggle"
            | "expand"
            | "scroll"
            | "press"
            | "drag"
    )
}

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

/// Small, user-facing snapshot consumed by actl-signal. It deliberately carries
/// summaries only. Raw audio, screenshots, prompts and secrets never enter it.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RealtimeDisplayState {
    pub version: u32,
    pub session_id: String,
    pub title: String,
    pub status: String,
    pub stage: String,
    #[serde(default)]
    pub function_call: String,
    #[serde(default)]
    pub actl_result: String,
    #[serde(default)]
    pub feedback: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub caption: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub live_transcript: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_transcript: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activity: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_enabled: Option<bool>,
    pub seq: u64,
    pub updated_ms: u64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub audit_write_failures: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audit_timeline: Vec<String>,
}

impl RealtimeDisplayState {
    pub fn is_active(&self) -> bool {
        !matches!(self.status.as_str(), "stopped" | "done" | "failed")
    }
}

/// Redacted session audit record. Raw media and prompts are intentionally excluded.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RealtimeAuditRecord {
    pub schema_version: u32,
    pub session_id: String,
    pub seq: u64,
    pub timestamp_ms: u64,
    pub kind: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub latency_ms: u64,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub links: serde_json::Value,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub data: serde_json::Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RealtimeControl {
    pub version: u32,
    pub session_id: String,
    pub command: String,
    pub requested_ms: u64,
}

impl SignalPaths {
    pub fn realtime_file(&self) -> std::path::PathBuf {
        self.dir.join("realtime.json")
    }

    pub fn realtime_control_file(&self) -> std::path::PathBuf {
        self.dir.join("realtime-control.json")
    }

    pub fn realtime_audit_file(&self) -> std::path::PathBuf {
        self.dir.join("realtime-events.jsonl")
    }

    pub fn open_realtime_audit(&self) -> std::io::Result<std::fs::File> {
        std::fs::create_dir_all(&self.dir)?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.realtime_audit_file())
    }

    pub fn read_realtime(&self) -> Option<RealtimeDisplayState> {
        let value: RealtimeDisplayState =
            serde_json::from_slice(&std::fs::read(self.realtime_file()).ok()?).ok()?;
        (value.version == REALTIME_DISPLAY_SCHEMA_VERSION
            && unix_ms().saturating_sub(value.updated_ms) <= 60_000)
            .then_some(value)
    }

    pub fn write_realtime(&self, value: &RealtimeDisplayState) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let tmp = self.dir.join("realtime.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec(value)?)?;
        std::fs::rename(tmp, self.realtime_file())
    }

    pub fn request_realtime(&self, session_id: &str, command: &str) -> std::io::Result<()> {
        let value = RealtimeControl {
            version: REALTIME_DISPLAY_SCHEMA_VERSION,
            session_id: session_id.to_string(),
            command: command.to_string(),
            requested_ms: unix_ms(),
        };
        let tmp = self.dir.join("realtime-control.json.tmp");
        std::fs::create_dir_all(&self.dir)?;
        std::fs::write(&tmp, serde_json::to_vec(&value)?)?;
        std::fs::rename(tmp, self.realtime_control_file())
    }

    pub fn read_realtime_control(&self, session_id: &str) -> Option<RealtimeControl> {
        let value: RealtimeControl =
            serde_json::from_slice(&std::fs::read(self.realtime_control_file()).ok()?).ok()?;
        (value.version == REALTIME_DISPLAY_SCHEMA_VERSION && value.session_id == session_id)
            .then_some(value)
    }

    pub fn take_realtime_control(&self, session_id: &str) -> Option<RealtimeControl> {
        let value = self.read_realtime_control(session_id)?;
        let _ = std::fs::remove_file(self.realtime_control_file());
        Some(value)
    }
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

    #[test]
    fn display_snapshot_round_trips_and_control_is_session_bound() {
        let root = std::env::temp_dir().join(format!("actl-realtime-display-{}", unix_ms()));
        let paths = SignalPaths::at(&root);
        let state = RealtimeDisplayState {
            version: REALTIME_DISPLAY_SCHEMA_VERSION,
            session_id: "rt-test".into(),
            title: "qwen".into(),
            status: "working".into(),
            stage: "正在执行本地工具".into(),
            function_call: "actl_snapshot".into(),
            actl_result: "ok".into(),
            feedback: String::new(),
            caption: String::new(),
            live_transcript: String::new(),
            last_transcript: String::new(),
            activity: Vec::new(),
            mic_enabled: None,
            screen_enabled: None,
            seq: 1,
            updated_ms: unix_ms(),
            input_tokens: 0,
            output_tokens: 0,
            total_tokens: 0,
            elapsed_ms: 0,
            audit_write_failures: 0,
            audit_timeline: Vec::new(),
        };
        paths
            .write_realtime(&state)
            .expect("write realtime display");
        assert_eq!(paths.read_realtime(), Some(state));
        paths
            .request_realtime("other-session", "stop")
            .expect("write stale control");
        assert!(paths.take_realtime_control("rt-test").is_none());
        paths
            .request_realtime("rt-test", "pause")
            .expect("write control");
        assert_eq!(
            paths.read_realtime_control("rt-test").map(|c| c.command),
            Some("pause".into())
        );
        assert_eq!(
            paths.take_realtime_control("rt-test").map(|c| c.command),
            Some("pause".into())
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
