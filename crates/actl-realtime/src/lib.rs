use std::collections::VecDeque;
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::{SystemTime, UNIX_EPOCH};

use actl_flow::realtime_prompt::RealtimePrompt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket, client_tls_with_config, stream::MaybeTlsStream};

mod audio;
mod audit;
mod desktop_context;
mod intake;
mod interaction;
mod media;
mod notepad;
mod vision_decision;
mod window_actions;
pub use media::{MediaCapture, spawn_media, spawn_media_capture};
use media::{MediaDiagnostic, ScreenCaptureResult};
pub use notepad::NotepadTrial;
pub use window_actions::WindowSession;

pub const DEFAULT_MODEL: &str = "qwen3.8-omni-flash-realtime";
pub const DEFAULT_URL: &str =
    "wss://dashscope.aliyuncs.com/api-ws/v1/realtime?model=qwen3.8-omni-flash-realtime";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealtimeConfig {
    pub url: String,
    pub model: String,
    pub api_key: String,
    pub prompt_path: String,
}

pub struct RealtimeDisplayPublisher {
    paths: actl_core::state::SignalPaths,
    state: actl_core::realtime::RealtimeDisplayState,
    started_ms: u64,
    audit: audit::Audit,
    base_instructions: String,
    desktop_frame: Option<desktop_context::BoundContext>,
    desktop_shape: Option<desktop_context::DesktopContext>,
}

use audit::AuditMetrics;

impl RealtimeDisplayPublisher {
    fn new(title: &str) -> Self {
        let started_ms = actl_core::state::unix_ms();
        Self {
            paths: actl_core::state::SignalPaths::default(),
            state: actl_core::realtime::RealtimeDisplayState {
                version: actl_core::realtime::REALTIME_DISPLAY_SCHEMA_VERSION,
                session_id: event_id("rt"),
                title: title.to_string(),
                status: "connecting".into(),
                stage: "连接中".into(),
                function_call: String::new(),
                actl_result: String::new(),
                feedback: String::new(),
                caption: String::new(),
                live_transcript: String::new(),
                last_transcript: String::new(),
                activity: Vec::new(),
                mic_enabled: None,
                screen_enabled: None,
                seq: 0,
                updated_ms: 0,
                input_tokens: 0,
                output_tokens: 0,
                total_tokens: 0,
                elapsed_ms: 0,
                audit_write_failures: 0,
                audit_timeline: Vec::new(),
            },
            started_ms,
            audit: audit::Audit::default(),
            base_instructions: String::new(),
            desktop_frame: None,
            desktop_shape: None,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.state.session_id
    }

    fn note_activity(&mut self, line: &str) {
        if self
            .state
            .activity
            .last()
            .is_some_and(|previous| previous == line)
        {
            return;
        }
        if self.state.activity.len() >= 4 {
            self.state.activity.remove(0);
        }
        self.state.activity.push(line.into());
    }

    pub fn publish(
        &mut self,
        status: &str,
        stage: &str,
        function_call: &str,
        actl_result: &str,
        feedback: &str,
    ) {
        self.state.status = status.to_string();
        self.state.stage = stage.to_string();
        self.state.function_call = function_call.to_string();
        self.state.actl_result = actl_result.to_string();
        self.state.feedback = feedback.to_string();
        self.state.seq = self.state.seq.saturating_add(1);
        self.state.updated_ms = actl_core::state::unix_ms();
        self.state.elapsed_ms = self.state.updated_ms.saturating_sub(self.started_ms);
        if let Err(error) = self.paths.write_realtime(&self.state) {
            eprintln!("[actl-realtime] realtime display state unavailable: {error}");
        }
        self.record(
            "display",
            status,
            Value::Null,
            json!({
                "stage":stage,
                "tool":audit::identifier(Some(function_call)),
                "actl_result":summarize_actl_result(actl_result)
            }),
            None,
            AuditMetrics::default(),
        );
    }

    pub fn fail(&mut self) {
        self.state.caption.clear();
        self.state.live_transcript.clear();
        self.state.last_transcript.clear();
        self.state.screen_enabled = None;
        self.state.mic_enabled = None;
        self.publish(
            "failed",
            "连接已中断",
            "",
            "",
            "可以重新启动会话。详情见诊断日志。",
        );
    }

    fn heartbeat(&mut self) {
        let now = actl_core::state::unix_ms();
        self.state.updated_ms = now;
        self.state.elapsed_ms = now.saturating_sub(self.started_ms);
        if let Err(error) = self.paths.write_realtime(&self.state) {
            eprintln!("[actl-realtime] realtime state refresh failed: {error}");
        }
    }

    fn control(&self) -> Option<actl_core::realtime::RealtimeControl> {
        self.paths.take_realtime_control(&self.state.session_id)
    }

    fn audit_media_diagnostics(&mut self, diagnostics: &Receiver<MediaDiagnostic>) {
        while let Ok(diagnostic) = diagnostics.try_recv() {
            if diagnostic.kind != "screen_capture" || self.audit.verbose {
                self.audit(
                    diagnostic.status,
                    diagnostic.kind,
                    Some(&diagnostic.detail),
                    AuditMetrics::default(),
                );
            }
            if self.state.is_active()
                && diagnostic.kind == "audio_capture"
                && matches!(diagnostic.status, "failed" | "stopped")
            {
                self.publish(
                    "media_error",
                    "麦克风不可用",
                    "",
                    "",
                    "请检查麦克风设备后重开会话。",
                );
            }
        }
    }
}

fn summarize_actl_result(value: &str) -> String {
    if value.is_empty() {
        return "none".to_string();
    }
    let Ok(result) = serde_json::from_str::<Value>(value) else {
        return "invalid_json".to_string();
    };
    if result["ok"] == true {
        return format!(
            "ok:{}",
            audit::identifier(result["command"].as_str()).unwrap_or("actl")
        );
    }
    let code = result["code"].as_str().or(result["error"]["code"].as_str());
    format!("error:{}", audit::identifier(code).unwrap_or("ACTL_FAILED"))
}

fn redact_url(value: &str) -> String {
    value.split('?').next().unwrap_or(value).to_string()
}

impl RealtimeConfig {
    pub fn from_env() -> Result<Self, String> {
        let api_key = env_or_dotenv("ACTL_OMNI_API_KEY")
            .ok_or_else(|| "ACTL_OMNI_API_KEY is missing".to_string())?;
        if api_key.trim().is_empty() {
            return Err("ACTL_OMNI_API_KEY is empty".to_string());
        }
        Ok(Self {
            url: env_or_dotenv("ACTL_OMNI_REALTIME_WS_URL")
                .unwrap_or_else(|| DEFAULT_URL.to_string()),
            model: env_or_dotenv("ACTL_OMNI_REALTIME_MODEL")
                .unwrap_or_else(|| DEFAULT_MODEL.to_string()),
            api_key,
            prompt_path: env::var("ACTL_REALTIME_PROMPT")
                .unwrap_or_else(|_| "skills/actl/prompts/realtime-agent.yml".to_string()),
        })
    }
}

fn env_or_dotenv(key: &str) -> Option<String> {
    env::var(key).ok().or_else(|| dotenv_value(key))
}

fn dotenv_value(key: &str) -> Option<String> {
    let Ok(contents) = fs::read_to_string(".env") else {
        return None;
    };
    for line in contents.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((file_key, value)) = line.split_once('=') else {
            continue;
        };
        if file_key.trim() == key {
            let value = value.trim().trim_matches(['"', '\'']);
            // Keep the file value verbatim. In particular, do not log or normalize secrets.
            // shortcut: only dotenv assignments are supported, use a dotenv loader if quoting grows.
            return Some(value.to_string());
        }
    }
    None
}

pub type QwenSocket = WebSocket<MaybeTlsStream<std::net::TcpStream>>;

/// Keeps only changed frames and bounds the visual context attached to the next turn.
/// The realtime image buffer is committed with audio, so sending every captured frame
/// would make one user turn contain the whole capture backlog.
#[derive(Debug, Clone)]
pub struct RollingVisualContext<T = Vec<u8>> {
    frames: VecDeque<T>,
    max_frames: usize,
}

impl<T> RollingVisualContext<T> {
    pub fn new(max_frames: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            max_frames: max_frames.max(1),
        }
    }

    pub fn push(&mut self, frame: T) {
        self.frames.push_back(frame);
        while self.frames.len() > self.max_frames {
            self.frames.pop_front();
        }
    }

    pub fn drain_for_turn(&mut self) -> impl Iterator<Item = T> + '_ {
        self.frames.drain(..)
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    fn latest_mut(&mut self) -> Option<&mut T> {
        self.frames.back_mut()
    }
}

#[derive(Debug, Clone)]
pub struct ScreenFrameGate {
    last_fingerprint: Option<u64>,
    last_sent_ms: u64,
    min_interval_ms: u64,
}

impl ScreenFrameGate {
    pub fn new(min_interval_ms: u64) -> Self {
        Self {
            last_fingerprint: None,
            last_sent_ms: 0,
            min_interval_ms,
        }
    }

    pub fn accept(&mut self, frame: &[u8], now_ms: u64) -> bool {
        self.accept_context(frame, now_ms, false)
    }

    fn accept_context(&mut self, frame: &[u8], now_ms: u64, context_changed: bool) -> bool {
        let fingerprint = frame_fingerprint(frame);
        if !context_changed
            && (self.last_fingerprint == Some(fingerprint)
                || now_ms.saturating_sub(self.last_sent_ms) < self.min_interval_ms)
        {
            return false;
        }
        self.last_fingerprint = Some(fingerprint);
        self.last_sent_ms = now_ms;
        true
    }
}

fn frame_fingerprint(frame: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    frame.len().hash(&mut hasher);
    let stride = (frame.len() / 64).max(1);
    for byte in frame.iter().step_by(stride) {
        byte.hash(&mut hasher);
    }
    hasher.finish()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionMode {
    Fast,
    Deep,
}

impl ExecutionMode {
    pub fn from_env() -> Self {
        Self::from_value(env::var("ACTL_REALTIME_EXECUTION_MODE").ok().as_deref())
    }

    fn from_value(value: Option<&str>) -> Self {
        match value {
            Some("deep") => Self::Deep,
            _ => Self::Fast,
        }
    }

    #[cfg(test)]
    fn from_env_for_test(value: &str) -> Self {
        Self::from_value(Some(value))
    }
}

pub fn verify_local_output(call: &FunctionCall, output: &Value) -> Result<(), String> {
    if output.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("fast execution returned an unsuccessful actl envelope".to_string());
    }
    match call.name.as_str() {
        "actl_list_windows" | "actl_front_report" | "actl_snapshot" | "actl_get" => Ok(()),
        _ => Err(format!("deep verifier does not allow {}", call.name)),
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LatencyCostSummary {
    pub responses: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub total_latency_ms: u64,
    pub max_latency_ms: u64,
}

pub fn summarize_usage(records: &[actl_core::realtime::RealtimeAuditRecord]) -> LatencyCostSummary {
    records
        .iter()
        .filter(|record| record.kind == "response_usage")
        .fold(LatencyCostSummary::default(), |mut summary, record| {
            summary.responses = summary.responses.saturating_add(1);
            summary.input_tokens = summary.input_tokens.saturating_add(record.input_tokens);
            summary.output_tokens = summary.output_tokens.saturating_add(record.output_tokens);
            summary.total_tokens = summary.total_tokens.saturating_add(record.total_tokens);
            summary.total_latency_ms = summary.total_latency_ms.saturating_add(record.latency_ms);
            summary.max_latency_ms = summary.max_latency_ms.max(record.latency_ms);
            summary
        })
}

pub fn set_read_timeout(
    socket: &mut QwenSocket,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let result = match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => Some(stream.set_read_timeout(Some(timeout))),
        MaybeTlsStream::Rustls(stream) => Some(stream.sock.set_read_timeout(Some(timeout))),
        _ => None,
    };
    result
        .ok_or_else(|| "unsupported realtime WebSocket stream".to_string())?
        .map_err(|e| format!("realtime read timeout setup failed: {e}"))
}

fn event_id(prefix: &str) -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    format!("{prefix}_{millis}")
}

pub fn connect_qwen(
    config: &RealtimeConfig,
    notepad_enabled: bool,
    window_session: Option<&str>,
) -> Result<(QwenSocket, Value, RealtimeDisplayPublisher), String> {
    let mut display = RealtimeDisplayPublisher::new(&config.model);
    if let Some(session) = window_session {
        display.state.session_id = session.to_owned();
    }
    display.audit(
        "started",
        "session",
        Some(&format!(
            "model={};url={}",
            config.model,
            redact_url(&config.url)
        )),
        AuditMetrics::default(),
    );
    display.publish("connecting", "正在连接助手", "", "", "");
    match open_qwen(
        config,
        &mut display,
        notepad_enabled,
        window_session.is_some(),
    ) {
        Ok((socket, updated)) => Ok((socket, updated, display)),
        Err(error) => {
            display.finish("failed", "phase=connect");
            display.fail();
            Err(error)
        }
    }
}

fn open_qwen(
    config: &RealtimeConfig,
    display: &mut RealtimeDisplayPublisher,
    notepad_enabled: bool,
    window_actions_enabled: bool,
) -> Result<(QwenSocket, Value), String> {
    let mut request = config
        .url
        .clone()
        .into_client_request()
        .map_err(|e| format!("invalid realtime URL: {e}"))?;
    request.headers_mut().insert(
        "Authorization",
        format!("Bearer {}", config.api_key)
            .parse()
            .map_err(|_| "invalid API key header".to_string())?,
    );
    let mut websocket_config = WebSocketConfig::default();
    websocket_config.max_message_size = Some(16 * 1024 * 1024);
    websocket_config.max_frame_size = Some(4 * 1024 * 1024);
    // DashScope currently advertises an unreachable IPv6 address on some Windows
    // networks. Resolve once and prefer IPv4 so the handshake does not stall on
    // the first IPv6 candidate.
    let host = request
        .uri()
        .host()
        .ok_or_else(|| "realtime URL has no host".to_string())?;
    let port = request.uri().port_u16().unwrap_or(443);
    let address = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("realtime DNS lookup failed: {e}"))?
        .find(|address| address.is_ipv4())
        .ok_or_else(|| "realtime DNS lookup returned no IPv4 address".to_string())?;
    display.audit(
        "started",
        "tcp_connect",
        Some(&format!("address={address}")),
        AuditMetrics::default(),
    );
    let stream =
        TcpStream::connect_timeout(&address, std::time::Duration::from_secs(8)).map_err(|e| {
            let message = format!("realtime TCP connect failed: {e}");
            display.audit(
                "failed",
                "tcp_connect",
                Some(&message),
                AuditMetrics::default(),
            );
            message
        })?;
    display.audit(
        "ok",
        "tcp_connect",
        Some(&format!("address={address}")),
        AuditMetrics::default(),
    );
    let handshake_timeout = Some(std::time::Duration::from_secs(5));
    stream
        .set_read_timeout(handshake_timeout)
        .and_then(|()| stream.set_write_timeout(handshake_timeout))
        .map_err(|error| format!("realtime socket timeout setup failed: {error}"))?;
    let (mut socket, _) = client_tls_with_config(request, stream, Some(websocket_config), None)
        .map_err(|e| {
            let message = format!("realtime websocket handshake failed: {e}");
            display.audit(
                "failed",
                "websocket_handshake",
                Some(&message),
                AuditMetrics::default(),
            );
            message
        })?;
    display.audit("ok", "websocket_handshake", None, AuditMetrics::default());
    let created = read_json(&mut socket).inspect_err(|_| {
        display.audit("failed", "session_created", None, AuditMetrics::default());
    })?;
    if created.get("type").and_then(Value::as_str) == Some("error") {
        let code = audit::identifier(created["error"]["code"].as_str()).unwrap_or("UNKNOWN");
        let message = format!("realtime server error: {code}");
        display.publish_event(&created);
        display.audit("failed", "session_created", None, AuditMetrics::default());
        return Err(message);
    }
    let prompt = actl_flow::realtime_prompt::load(std::path::Path::new(&config.prompt_path))
        .map_err(|e| {
            let message = format!("prompt load failed: {e}");
            display.audit("failed", "prompt_load", None, AuditMetrics::default());
            message
        })?;
    display.audit(
        "ok",
        "prompt_load",
        Some(&format!("path={}", config.prompt_path)),
        AuditMetrics::default(),
    );
    let mut session = session_update(config, &prompt).inspect_err(|_| {
        display.audit(
            "failed",
            "session_update_build",
            None,
            AuditMetrics::default(),
        );
    })?;
    if config.model == DEFAULT_MODEL {
        display.base_instructions = session["session"]["instructions"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
    }
    if notepad_enabled && let Some(tools) = session["session"]["tools"].as_array_mut() {
        tools.push(notepad::schema());
    }
    if window_actions_enabled && let Some(tools) = session["session"]["tools"].as_array_mut() {
        tools.extend(window_actions::schemas());
        tools.extend(interaction::schemas());
        if vision_decision::key().is_some() {
            tools.push(vision_decision::schema());
        }
    }
    socket
        .send(Message::Text(session.to_string().into()))
        .map_err(|e| {
            let message = format!("session.update send failed: {e}");
            display.audit("failed", "session_update", None, AuditMetrics::default());
            message
        })?;
    display.audit("sent", "session_update", None, AuditMetrics::default());
    let updated = read_json(&mut socket).inspect_err(|_| {
        display.audit("failed", "session_update", None, AuditMetrics::default());
    })?;
    if updated.get("type").and_then(Value::as_str) == Some("error") {
        let code = audit::identifier(updated["error"]["code"].as_str()).unwrap_or("UNKNOWN");
        let message = format!("session.update rejected: {code}");
        display.publish_event(&updated);
        display.audit("failed", "session_update", None, AuditMetrics::default());
        return Err(message);
    }
    display.audit(
        "ok",
        "session_update",
        Some("server=session.updated"),
        AuditMetrics::default(),
    );
    display.publish("connected", "连接已建立", "", "", "");
    Ok((socket, updated))
}

mod session;
pub use session::{
    serve_function_calls, serve_function_calls_with_display,
    serve_function_calls_with_display_and_media, serve_session, serve_text_session,
};

fn process_screen_capture(
    result: ScreenCaptureResult,
    gate: &mut ScreenFrameGate,
    display: Option<&mut RealtimeDisplayPublisher>,
    pending: Option<&mut desktop_context::Frame>,
) -> Option<desktop_context::Frame> {
    let valid_jpeg = validate_screen_frame(&result.jpeg).is_ok();
    let mut display = display;
    if let Some(display) = display
        .as_deref_mut()
        .filter(|d| !valid_jpeg || d.audit.verbose)
    {
        display.record("screen_capture", if valid_jpeg { "captured" } else { "rejected" },
            Value::Null, json!({"bytes":result.jpeg.len(), "exit_code":result.exit_code,
                "gdi_access_denied":result.stderr.contains("error 5"),"capture_error":result.error.is_some(),
                "capture_ms":audit::ms(result.started)}), None, AuditMetrics::default());
    }
    let shape = result.desktop.as_ref().map(|observed| &observed.context);
    let context_changed = shape.is_some_and(|shape| {
        display.as_ref().is_some_and(|display| {
            !display.base_instructions.is_empty() && display.desktop_shape.as_ref() != Some(shape)
        })
    });
    if !valid_jpeg {
        return None;
    }
    if !gate.accept_context(&result.jpeg, actl_core::state::unix_ms(), context_changed) {
        // Refresh the sample and timestamps of an unsent identical image together.
        if let Some(pending) = pending.filter(|frame| frame.jpeg == result.jpeg) {
            *pending = result.into_frame();
        }
        return None;
    }
    if let Some(display) = display {
        display.desktop_shape = shape.cloned();
    }
    Some(result.into_frame())
}

fn audio_has_signal(pcm: &[u8]) -> bool {
    let (samples, _) = pcm.as_chunks::<2>();
    let active = samples
        .iter()
        .filter(|sample| {
            let value = i16::from_le_bytes([sample[0], sample[1]]).unsigned_abs();
            value >= 800
        })
        .count();
    active.saturating_mul(10) > samples.len()
}

fn read_json<S: Read + Write>(socket: &mut WebSocket<S>) -> Result<Value, String> {
    let message = socket
        .read()
        .map_err(|e| format!("realtime receive failed: {e}"))?;
    match message {
        Message::Text(text) => {
            serde_json::from_str(&text).map_err(|e| format!("invalid realtime JSON: {e}"))
        }
        other => Err(format!("expected realtime JSON event, received {}", other)),
    }
}

pub fn audio_append_event(pcm: &[u8]) -> Value {
    json!({
        "event_id": event_id("audio"),
        "type": "input_audio_buffer.append",
        "audio": base64_encode(pcm)
    })
}

fn validate_screen_frame(jpeg: &[u8]) -> Result<(), &'static str> {
    if jpeg.len() > 190 * 1024 {
        return Err("screen frame exceeds the 190 KiB raw image budget");
    }
    if !is_jpeg(jpeg) {
        return Err("screen frame must be JPEG data");
    }
    Ok(())
}

pub fn image_append_event(jpeg: &[u8]) -> Result<Value, String> {
    validate_screen_frame(jpeg)?;
    Ok(json!({
        "event_id": event_id("image"),
        "type": "input_image_buffer.append",
        "image": base64_encode(jpeg)
    }))
}

pub fn input_commit_event() -> Value {
    json!({"event_id": event_id("commit"), "type":"input_audio_buffer.commit"})
}

pub fn response_create_event() -> Value {
    json!({"event_id": event_id("response"), "type":"response.create"})
}

pub fn text_input_events(text: &str) -> [Value; 2] {
    [
        json!({
            "event_id": format!("text_{}", actl_core::new_snapshot_id()),
            "type": "conversation.item.create",
            "item": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}
        }),
        json!({"event_id": event_id("response"), "type": "response.create"}),
    ]
}

pub fn send_text<S: Read + Write>(socket: &mut WebSocket<S>, text: &str) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("text input must not be empty".to_string());
    }
    for event in text_input_events(text) {
        socket
            .send(Message::Text(event.to_string().into()))
            .map_err(|e| format!("text input send failed: {e}"))?;
    }
    Ok(())
}

pub fn send_text_with_media<S: Read + Write>(
    socket: &mut WebSocket<S>,
    text: &str,
    media: &mut MediaCapture,
    display: &mut RealtimeDisplayPublisher,
) -> Result<(), String> {
    let mut gate = ScreenFrameGate::new(
        env::var("ACTL_REALTIME_SCREEN_MIN_INTERVAL_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(900),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1200);
    let mut image_submitted = false;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match media.screen_rx.recv_timeout(remaining) {
            Ok(result) => {
                if let Some(frame) =
                    process_screen_capture(result, &mut gate, Some(&mut *display), None)
                {
                    send_audio(socket, &[0; 640])?;
                    display.audit(
                        "primed",
                        "audio_buffer",
                        Some("bytes=640;reason=image_protocol"),
                        AuditMetrics::default(),
                    );
                    let bytes = frame.jpeg.len();
                    send_captured_frame(socket, frame, Some(display))?;
                    image_submitted = true;
                    display.audit(
                        "submitted",
                        "screen_frame",
                        Some(&format!("bytes={bytes};reason=text_input")),
                        AuditMetrics::default(),
                    );
                    while let Ok(result) = media.screen_rx.try_recv() {
                        if let Some(frame) =
                            process_screen_capture(result, &mut gate, Some(&mut *display), None)
                        {
                            let bytes = frame.jpeg.len();
                            send_captured_frame(socket, frame, Some(display))?;
                            image_submitted = true;
                            display.audit(
                                "submitted",
                                "screen_frame",
                                Some(&format!("bytes={bytes};reason=text_input")),
                                AuditMetrics::default(),
                            );
                        }
                    }
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    if image_submitted {
        let commit_id = commit_input(socket)?;
        display.commit_audit(
            commit_id,
            "text_screen",
            json!({"synthetic_audio_chunks":1}),
            false,
        );
        display.audit(
            "committed",
            "screen_frame",
            Some("reason=text_input"),
            AuditMetrics::default(),
        );
    }
    if text.trim().is_empty() {
        return Err("text input must not be empty".to_string());
    }
    let [input, _] = text_input_events(text);
    session::send_event(socket, input)?;
    session::send_event(socket, desktop_context::response_event(display))
}

fn send_captured_frame<S: Read + Write>(
    socket: &mut WebSocket<S>,
    frame: desktop_context::Frame,
    display: Option<&mut RealtimeDisplayPublisher>,
) -> Result<(), String> {
    let event = image_append_event(&frame.jpeg)?;
    let frame_id = event["event_id"].as_str().unwrap_or_default().to_owned();
    session::send_event(socket, event)?;
    if let Some(display) = display {
        display.desktop_frame = frame.bind(frame_id);
    }
    Ok(())
}

pub fn send_audio<S: Read + Write>(socket: &mut WebSocket<S>, pcm: &[u8]) -> Result<(), String> {
    socket
        .send(Message::Text(audio_append_event(pcm).to_string().into()))
        .map_err(|e| format!("audio input send failed: {e}"))
}

pub fn send_screen_frame<S: Read + Write>(
    socket: &mut WebSocket<S>,
    jpeg: &[u8],
) -> Result<(), String> {
    let event = image_append_event(jpeg)?;
    socket
        .send(Message::Text(event.to_string().into()))
        .map_err(|e| format!("screen frame send failed: {e}"))
}

fn commit_input<S: Read + Write>(socket: &mut WebSocket<S>) -> Result<String, String> {
    let event = input_commit_event();
    let commit_id = event["event_id"]
        .as_str()
        .ok_or("missing local commit event ID")?
        .to_owned();
    socket
        .send(Message::Text(event.to_string().into()))
        .map_err(|e| format!("input commit send failed: {e}"))?;
    Ok(commit_id)
}

fn is_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && bytes[0] == 0xff
        && bytes[1] == 0xd8
        && bytes[bytes.len() - 2] == 0xff
        && bytes[bytes.len() - 1] == 0xd9
}

fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        output.push(ALPHABET[(first >> 2) as usize] as char);
        output.push(ALPHABET[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        output.push(if chunk.len() > 1 {
            ALPHABET[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char
        } else {
            '='
        });
        output.push(if chunk.len() > 2 {
            ALPHABET[(third & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    output
}

pub fn session_update(config: &RealtimeConfig, prompt: &RealtimePrompt) -> Result<Value, String> {
    let rendered = prompt
        .render()
        .map_err(|e| format!("prompt render failed: {e}"))?;
    let tools = local_tools();
    Ok(json!({
        "type": "session.update",
        "session": {
            "model": config.model,
            "modalities": ["text"],
            "instructions": rendered.system,
            "audio": {
                "input": {"format": {"type": "pcm", "sample_rate": 16000}}
            },
            "video": {"input": {"representation_compact": "normal"}},
            "turn_detection": null,
            "tools": tools
        }
    }))
}

pub fn local_tools() -> Vec<Value> {
    [
        (
            "actl_list_windows",
            "List local windows and monitor topology",
            json!({"type":"object","properties":{},"additionalProperties":false}),
        ),
        ("actl_snapshot", "Read the foreground window or a window from the latest list", json!({"type":"object","properties":{"hwnd":{"type":"integer","minimum":1}},"additionalProperties":false})),
        ("actl_front_report", "Read modal state for a window from the latest list. Supply its HWND.", json!({"type":"object","properties":{"hwnd":{"type":"integer","minimum":1}},"required":["hwnd"],"additionalProperties":false})),
        ("actl_get", "Read a property of an element bound to a window and a local snapshot", json!({"type":"object","properties":{"ref":{"type":"string"},"hwnd":{"type":"integer"},"snapshot":{"type":"string"},"property":{"type":"string"}},"required":["ref","hwnd","snapshot","property"],"additionalProperties":false})),
    ].into_iter().map(|(name, description, parameters)| json!({"type":"function","function":{"name":name,"description":description,"parameters":parameters}})).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FunctionCall {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

fn local_arguments(call: &FunctionCall) -> Result<Vec<String>, String> {
    Ok(match call.name.as_str() {
        "actl_list_windows" if call.arguments == json!({}) => {
            vec!["list-windows".to_string(), "--native".to_string()]
        }
        "actl_snapshot" if call.arguments == json!({}) => {
            vec!["snapshot".into(), "--skeleton".into()]
        }
        "actl_snapshot" | "actl_front_report" => {
            let hwnd = call.arguments["hwnd"]
                .as_u64()
                .filter(|hwnd| (1..=isize::MAX as u64).contains(hwnd))
                .filter(|_| {
                    call.arguments
                        .as_object()
                        .is_some_and(|args| args.len() == 1)
                })
                .ok_or("expected a valid window handle as hwnd")?;
            if call.name == "actl_snapshot" {
                vec![
                    "snapshot".into(),
                    "--skeleton".into(),
                    "--hwnd".into(),
                    hwnd.to_string(),
                ]
            } else {
                vec![
                    "front-report".into(),
                    "--app".into(),
                    format!("hwnd:{hwnd}"),
                ]
            }
        }
        "actl_get" => {
            let object = call
                .arguments
                .as_object()
                .ok_or_else(|| "actl_get arguments must be an object".to_string())?;
            let reference = object
                .get("ref")
                .and_then(Value::as_str)
                .ok_or_else(|| "actl_get.ref is required".to_string())?;
            let property = object
                .get("property")
                .and_then(Value::as_str)
                .ok_or_else(|| "actl_get.property is required".to_string())?;
            let hwnd = object
                .get("hwnd")
                .and_then(Value::as_u64)
                .filter(|hwnd| *hwnd > 0 && *hwnd <= isize::MAX as u64)
                .ok_or("actl_get.hwnd is required")?;
            let snapshot = object
                .get("snapshot")
                .and_then(Value::as_str)
                .filter(|id| {
                    id.strip_prefix('s').is_some_and(|hash| {
                        (1..=24).contains(&hash.len())
                            && hash.bytes().all(|b| b.is_ascii_hexdigit())
                    })
                })
                .ok_or("actl_get.snapshot is required")?;
            if !reference
                .strip_prefix("@e")
                .is_some_and(|n| n.parse::<u32>().is_ok_and(|n| n > 0))
            {
                return Err("actl_get requires a snapshot ref".into());
            }
            vec![
                "get".to_string(),
                reference.to_string(),
                format!("--property={property}"),
                format!("--app=hwnd:{hwnd}"),
                format!("--snapshot={snapshot}"),
            ]
        }
        _ => {
            return Err(format!(
                "function is not in the local read-only allowlist: {}",
                call.name
            ));
        }
    })
}

pub fn dispatch_local(call: &FunctionCall, actl_bin: Option<&str>) -> Result<Value, String> {
    let args = local_arguments(call)?;
    let bin = actl_bin.unwrap_or("actl");
    #[cfg(test)]
    let mut command = if bin.ends_with(".cmd") || bin.ends_with(".bat") {
        let mut command = Command::new("cmd.exe");
        command.arg("/D").arg("/S").arg("/C").arg(bin);
        command
    } else {
        Command::new(bin)
    };
    #[cfg(test)]
    let output = command
        .args(&args)
        .output()
        .map_err(|e| format!("actl launch failed: {e}"))?;
    #[cfg(not(test))]
    let output = Command::new(bin)
        .args(&args)
        .output()
        .map_err(|e| format!("actl launch failed: {e}"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: Value =
        serde_json::from_str(&stdout).map_err(|e| format!("actl returned invalid JSON: {e}"))?;
    if !output.status.success() {
        return Err(format!("actl failed: {value}"));
    }
    Ok(value)
}

fn compact_window_inventory(mut output: Value) -> Value {
    if let Some(windows) = output["data"]["windows"].as_array_mut() {
        windows.retain(|window| {
            (window["visible"] != false || window["minimized"] == true)
                && window["title"]
                    .as_str()
                    .is_some_and(|title| !title.trim().is_empty())
        });
        windows.sort_by_key(|window| {
            (
                window["foreground"] != true,
                window["z_order"].as_u64().unwrap_or(u64::MAX),
            )
        });
        let count = windows.len();
        windows.truncate(20);
        for window in windows.iter_mut() {
            if let Some(title) = window["title"].as_str() {
                window["title"] = json!(title.chars().take(100).collect::<String>());
            }
        }
        output["data"]["count"] = json!(windows.len());
        output["data"]["truncated"] = json!(count > 20);
    }
    output
}

fn start_read_tool(
    event: &Value,
    bin: Option<&str>,
    mode: ExecutionMode,
    session_id: Option<&str>,
) -> Result<notepad::PendingWrite, Value> {
    let id = event["call_id"].as_str().unwrap_or_default();
    let Some(tool) = local_tools()
        .into_iter()
        .filter_map(|schema| match schema["function"]["name"].as_str() {
            Some("actl_list_windows") => Some("actl_list_windows"),
            Some("actl_snapshot") => Some("actl_snapshot"),
            Some("actl_front_report") => Some("actl_front_report"),
            Some("actl_get") => Some("actl_get"),
            _ => None,
        })
        .find(|tool| event["name"] == *tool)
    else {
        return Err(function_call_output(
            id,
            notepad::rejected("TOOL_UNAVAILABLE"),
        ));
    };
    let arguments = event["arguments"]
        .as_str()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or(Value::Null);
    let call = FunctionCall {
        name: tool.into(),
        arguments,
    };
    let Ok(args) = local_arguments(&call) else {
        return Err(function_call_output(id, notepad::rejected("PROTOCOL")));
    };
    let bin = bin
        .map(std::path::PathBuf::from)
        .or_else(|| {
            env::current_exe()
                .ok()
                .map(|exe| exe.with_file_name("actl.exe"))
                .filter(|exe| exe.is_file())
        })
        .unwrap_or_else(|| "actl".into());
    Ok(notepad::PendingWrite::spawn(
        id,
        tool,
        session_id,
        move |cancelled| {
            let mut command = notepad::local_actl(&bin);
            command.args(args);
            let mut result = match notepad::run_local(command, || {
                cancelled.load(std::sync::atomic::Ordering::Acquire)
            }) {
                Ok((true, value)) => value,
                Ok((false, value)) => json!({"ok":false,"code":value["error"]["code"]}),
                Err(code) => notepad::rejected(code),
            };
            if mode == ExecutionMode::Deep
                && result["ok"] == true
                && verify_local_output(&call, &result).is_err()
            {
                return notepad::rejected("OBSERVATION_FAILED");
            }
            if tool == "actl_list_windows" {
                result = compact_window_inventory(result);
            }
            result
        },
    ))
}

pub fn function_call_output(call_id: &str, output: Value) -> Value {
    function_call_output_ref(call_id, &output)
}

fn function_call_output_ref(call_id: &str, output: &Value) -> Value {
    json!({"type":"conversation.item.create","item":{"type":"function_call_output","call_id":call_id,"output":output.to_string()}})
}

/// Handles the terminal Qwen function-call event and returns the two client events
/// required for continuation. The dispatcher remains local and allowlisted.
pub fn handle_function_call_event(
    event: &Value,
    actl_bin: Option<&str>,
) -> Result<Option<Vec<Value>>, String> {
    handle_function_call_event_with_mode(event, actl_bin, ExecutionMode::Fast)
}

pub fn handle_function_call_event_with_mode(
    event: &Value,
    actl_bin: Option<&str>,
    mode: ExecutionMode,
) -> Result<Option<Vec<Value>>, String> {
    if event.get("type").and_then(Value::as_str) != Some("response.function_call_arguments.done") {
        return Ok(None);
    }
    let call_id = event
        .get("call_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "function call is missing call_id".to_string())?;
    let name = event
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "function call is missing name".to_string())?;
    let arguments_text = event
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or("{}");
    let arguments = serde_json::from_str(arguments_text)
        .map_err(|e| format!("function arguments are invalid JSON: {e}"))?;
    let call = FunctionCall {
        name: name.to_string(),
        arguments,
    };
    let output = match dispatch_local(&call, actl_bin) {
        Ok(value) => value,
        Err(error) => json!({"ok":false,"error":error}),
    };
    if mode == ExecutionMode::Deep {
        verify_local_output(&call, &output)?;
    }
    Ok(Some(vec![
        function_call_output(call_id, output),
        json!({"type":"response.create"}),
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_update_contains_local_tools_and_prompt() {
        let config = RealtimeConfig {
            url: DEFAULT_URL.into(),
            model: DEFAULT_MODEL.into(),
            api_key: "x".into(),
            prompt_path: "x".into(),
        };
        let prompt = RealtimePrompt {
            schema_version: 1,
            name: "test".into(),
            description: String::new(),
            model: DEFAULT_MODEL.into(),
            system: "act safely".into(),
            user_instruction: String::new(),
            rules: vec!["observe".into()],
            safety: Default::default(),
            tools: vec![],
        };
        let event = session_update(&config, &prompt).expect("session event");
        assert_eq!(event["type"], "session.update");
        assert_eq!(event["session"]["model"], DEFAULT_MODEL);
        assert_eq!(event["session"]["modalities"], json!(["text"]));
        assert_eq!(event["session"]["tools"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn unknown_function_is_rejected_before_process_launch() {
        let call = FunctionCall {
            name: "actl_click".into(),
            arguments: json!({}),
        };
        assert!(dispatch_local(&call, Some("does-not-exist")).is_err());
    }

    #[test]
    fn realtime_observation_arguments_match_cli_contract() {
        let args = |name: &str, arguments| {
            local_arguments(&FunctionCall {
                name: name.into(),
                arguments,
            })
        };
        assert_eq!(
            args("actl_snapshot", json!({})).unwrap(),
            ["snapshot", "--skeleton"]
        );
        assert_eq!(
            args("actl_snapshot", json!({"hwnd":42})).unwrap(),
            ["snapshot", "--skeleton", "--hwnd", "42"]
        );
        assert_eq!(
            args("actl_front_report", json!({"hwnd":42})).unwrap(),
            ["front-report", "--app", "hwnd:42"]
        );
        assert!(args("actl_front_report", json!({})).is_err());
    }

    #[test]
    fn get_arguments_are_mapped_without_shell_interpolation() {
        let call = FunctionCall {
            name: "actl_get".into(),
            arguments: json!({"ref":"@e1","property":"name","hwnd":42,"snapshot":"s123"}),
        };
        assert_eq!(
            local_arguments(&call).unwrap(),
            [
                "get",
                "@e1",
                "--property=name",
                "--app=hwnd:42",
                "--snapshot=s123"
            ]
        );
        let mut invalid = call;
        invalid.arguments["snapshot"] = json!("../../other");
        assert!(local_arguments(&invalid).is_err());
    }

    #[test]
    fn function_call_event_rejects_unknown_tools_without_shelling_out() {
        let event = json!({"type":"response.function_call_arguments.done","call_id":"c1","name":"actl_click","arguments":"{}"});
        let messages = handle_function_call_event(&event, Some("does-not-exist"))
            .expect("event handled")
            .expect("messages");
        assert_eq!(messages[0]["item"]["call_id"], "c1");
        assert_eq!(messages[1]["type"], "response.create");
        assert!(messages[0]["item"]["output"].as_str().is_some());
    }

    #[test]
    fn websocket_function_call_round_trip_dispatches_local_read_only_actl() {
        use std::net::TcpListener;
        use std::thread;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fixture");
        let address = listener.local_addr().expect("fixture address");
        let script =
            std::env::temp_dir().join(format!("actl-realtime-e2e-{}.cmd", event_id("test")));
        fs::write(
            &script,
            "@echo {\"ok\":true,\"data\":{\"source\":\"fixture\"}}\r\n",
        )
        .expect("write fixture actl");
        let server = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept fixture client");
            let mut socket = tungstenite::accept(stream).expect("websocket fixture handshake");
            socket
                .send(Message::Text(
                    json!({"type":"response.function_call_arguments.done","call_id":"call_e2e","name":"actl_snapshot","arguments":"{}"})
                        .to_string()
                        .into(),
                ))
                .expect("send model function call");
            let first = socket.read().expect("read function output");
            let second = socket.read().expect("read continuation");
            socket
                .send(Message::Text(
                    json!({"type":"response.done"}).to_string().into(),
                ))
                .expect("send response done");
            (first, second)
        });
        let (client, _) =
            tungstenite::connect(format!("ws://{address}")).expect("websocket fixture client");
        let handled = serve_function_calls(client, script.to_str()).expect("serve call");
        assert_eq!(handled, 1);
        let (first, second) = server.join().expect("join fixture server");
        let first = match first {
            Message::Text(text) => serde_json::from_str::<Value>(&text).expect("output JSON"),
            other => panic!("expected output text, got {other:?}"),
        };
        assert_eq!(first["item"]["type"], "function_call_output");
        assert_eq!(first["item"]["call_id"], "call_e2e");
        assert!(
            first["item"]["output"]
                .as_str()
                .is_some_and(|value| value.contains("fixture"))
        );
        let second = match second {
            Message::Text(text) => serde_json::from_str::<Value>(&text).expect("continuation JSON"),
            other => panic!("expected continuation text, got {other:?}"),
        };
        assert_eq!(second["type"], "response.create");
        let _ = fs::remove_file(script);
    }

    #[test]
    fn media_events_encode_audio_and_validate_jpeg_frames() {
        let audio = audio_append_event(b"foo");
        assert_eq!(audio["type"], "input_audio_buffer.append");
        assert_eq!(audio["audio"], "Zm9v");
        assert_eq!(
            image_append_event(&[0xff, 0xd8, 1, 0xff, 0xd9]).expect("jpeg frame")["type"],
            "input_image_buffer.append"
        );
        assert!(image_append_event(b"png").is_err());
        assert!(image_append_event(&vec![0xff; 190 * 1024 + 1]).is_err());
        assert_eq!(input_commit_event()["type"], "input_audio_buffer.commit");
    }

    #[test]
    fn audio_device_parser_selects_only_audio_sources() {
        let listing = r#"
[dshow] "Camera" (video)
[dshow] "麦克风阵列" (audio)
"#;
        assert_eq!(
            media::parse_audio_device(listing).as_deref(),
            Some("麦克风阵列")
        );
        assert_eq!(
            media::parse_audio_device("[dshow] \"Camera\" (video)"),
            None
        );
    }

    #[test]
    fn text_input_emits_user_message_and_response_request() {
        let events = text_input_events("读取前台窗口");
        assert_eq!(events[0]["type"], "conversation.item.create");
        assert_eq!(events[0]["item"]["content"][0]["text"], "读取前台窗口");
        assert_eq!(events[1]["type"], "response.create");
    }

    #[test]
    fn audio_signal_gate_ignores_silence_and_detects_voice_level_samples() {
        assert!(!audio_has_signal(&[0, 0, 10, 0]));
        assert!(audio_has_signal(&[0xB0, 0x04, 0xB0, 0x04, 0xB0, 0x04]));
    }

    #[test]
    fn screen_gate_drops_unchanged_frames_and_enforces_interval() {
        let mut gate = ScreenFrameGate::new(900);
        let frame = b"jpeg-frame";
        assert!(gate.accept(frame, 1_000));
        assert!(!gate.accept(frame, 2_000));
        assert!(!gate.accept(b"different-frame", 1_500));
        assert!(gate.accept(b"different-frame", 2_000));
    }

    #[test]
    fn rolling_visual_context_keeps_only_a_bounded_window() {
        let mut context = RollingVisualContext::new(2);
        context.push(vec![1]);
        context.push(vec![2]);
        context.push(vec![3]);
        assert_eq!(context.len(), 2);
        let frames: Vec<_> = context.drain_for_turn().collect();
        assert_eq!(frames, vec![vec![2], vec![3]]);
        assert_eq!(context.len(), 0);
    }

    #[test]
    fn deep_execution_verifier_is_separate_from_fast_execution() {
        let call = FunctionCall {
            name: "actl_snapshot".into(),
            arguments: json!({}),
        };
        assert!(verify_local_output(&call, &json!({"ok":true})).is_ok());
        assert!(verify_local_output(&call, &json!({"ok":false})).is_err());
        assert_eq!(
            ExecutionMode::Fast,
            ExecutionMode::from_env_for_test("fast")
        );
        assert_eq!(
            ExecutionMode::Deep,
            ExecutionMode::from_env_for_test("deep")
        );
    }

    #[test]
    fn bounded_context_reduces_latency_and_token_cost_in_comparison_fixture() {
        let baseline = vec![
            audit_usage(2_453, 1_335, 17),
            audit_usage(15_752, 35_466, 506),
        ];
        let bounded = vec![audit_usage(2_453, 1_335, 17), audit_usage(2_100, 1_420, 90)];
        let baseline = summarize_usage(&baseline);
        let bounded = summarize_usage(&bounded);
        assert!(bounded.input_tokens < baseline.input_tokens);
        assert!(bounded.total_latency_ms < baseline.total_latency_ms);
        assert!(bounded.max_latency_ms < baseline.max_latency_ms);
    }

    fn audit_usage(
        latency_ms: u64,
        input_tokens: u64,
        output_tokens: u64,
    ) -> actl_core::realtime::RealtimeAuditRecord {
        actl_core::realtime::RealtimeAuditRecord {
            schema_version: actl_core::realtime::REALTIME_AUDIT_SCHEMA_VERSION,
            session_id: "test".into(),
            seq: 1,
            timestamp_ms: 0,
            kind: "response_usage".into(),
            status: "ok".into(),
            detail: None,
            input_tokens,
            output_tokens,
            total_tokens: input_tokens + output_tokens,
            latency_ms,
            elapsed_ms: 0,
            links: Value::Null,
            data: Value::Null,
        }
    }
}
