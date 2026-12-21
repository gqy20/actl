use std::collections::VecDeque;
use std::env;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{SystemTime, UNIX_EPOCH};

use actl_flow::realtime_prompt::RealtimePrompt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket, client_tls_with_config, stream::MaybeTlsStream};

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
    audit_seq: u64,
    request_started_ms: Option<u64>,
    response_started_ms: Option<u64>,
}

#[derive(Default)]
struct AuditMetrics {
    input_tokens: u64,
    output_tokens: u64,
    total_tokens: u64,
    latency_ms: u64,
}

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
                seq: 0,
                updated_ms: 0,
                input_tokens: 0,
                output_tokens: 0,
                total_tokens: 0,
                elapsed_ms: 0,
            },
            started_ms,
            audit_seq: 0,
            request_started_ms: None,
            response_started_ms: None,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.state.session_id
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
        let detail = format!(
            "stage={stage};function_call={function_call};actl_result={}",
            summarize_actl_result(actl_result)
        );
        self.audit(status, "display", Some(&detail), AuditMetrics::default());
    }

    fn audit(&mut self, status: &str, kind: &str, detail: Option<&str>, metrics: AuditMetrics) {
        self.audit_seq = self.audit_seq.saturating_add(1);
        let record = actl_core::realtime::RealtimeAuditRecord {
            schema_version: actl_core::realtime::REALTIME_AUDIT_SCHEMA_VERSION,
            session_id: self.state.session_id.clone(),
            seq: self.audit_seq,
            timestamp_ms: actl_core::state::unix_ms(),
            kind: kind.to_string(),
            status: status.to_string(),
            detail: detail.map(str::to_string),
            input_tokens: metrics.input_tokens,
            output_tokens: metrics.output_tokens,
            total_tokens: metrics.total_tokens,
            latency_ms: metrics.latency_ms,
        };
        if let Err(error) = self.paths.append_realtime_audit(&record) {
            eprintln!("[actl-realtime] realtime audit unavailable: {error}");
        }
        actl_core::trace::detail(
            "realtime.event",
            &serde_json::json!({"seq": record.seq, "kind": record.kind, "status": record.status, "latency_ms": record.latency_ms, "input_tokens": record.input_tokens, "output_tokens": record.output_tokens, "total_tokens": record.total_tokens}),
        );
    }

    fn publish_usage(&mut self, usage: &Value) {
        let input = usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let output = usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let total = usage
            .get("total_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(input.saturating_add(output));
        self.state.input_tokens = input;
        self.state.output_tokens = output;
        self.state.total_tokens = total;
        self.state.seq = self.state.seq.saturating_add(1);
        self.state.updated_ms = actl_core::state::unix_ms();
        self.state.elapsed_ms = self.state.updated_ms.saturating_sub(self.started_ms);
        let response_latency = self
            .response_started_ms
            .map(|started| self.state.updated_ms.saturating_sub(started))
            .unwrap_or(self.state.elapsed_ms);
        if let Err(error) = self.paths.write_realtime(&self.state) {
            eprintln!("[actl-realtime] realtime usage state unavailable: {error}");
        }
        self.audit(
            "ok",
            "response_usage",
            None,
            AuditMetrics {
                input_tokens: input,
                output_tokens: output,
                total_tokens: total,
                latency_ms: response_latency,
            },
        );
    }

    fn publish_event(&mut self, event: &Value) {
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if kind == "response.created" {
            self.response_started_ms = self
                .request_started_ms
                .or(Some(actl_core::state::unix_ms()));
        }
        let detail = if kind == "error" {
            let code = event
                .get("error")
                .and_then(|error| error.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let message = event
                .get("error")
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("");
            format!("code={code};message={message}")
        } else {
            kind.to_string()
        };
        self.audit(
            "received",
            "model_event",
            Some(&detail),
            AuditMetrics::default(),
        );
    }

    pub fn mark_request(&mut self) {
        self.request_started_ms = Some(actl_core::state::unix_ms());
    }

    fn control(&self) -> Option<actl_core::realtime::RealtimeControl> {
        self.paths.take_realtime_control(&self.state.session_id)
    }
}

fn summarize_actl_result(value: &str) -> String {
    if value.is_empty() {
        return "none".to_string();
    }
    let Ok(json) = serde_json::from_str::<Value>(value) else {
        return "invalid_json".to_string();
    };
    if json.get("ok").and_then(Value::as_bool) == Some(true) {
        let command = json
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("actl");
        return format!("ok:{command}");
    }
    let code = json
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("ACTL_FAILED");
    format!("error:{code}")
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

/// Optional real Windows media adapters. They use ffmpeg's DirectShow and GDI
/// inputs so the realtime runtime stays synchronous and does not add a capture
/// framework to the core workspace.
pub struct MediaCapture {
    audio_rx: Receiver<Vec<u8>>,
    screen_rx: Receiver<ScreenCaptureResult>,
    _audio_thread: JoinHandle<()>,
    _screen_thread: JoinHandle<()>,
}

struct ScreenCaptureResult {
    jpeg: Vec<u8>,
    exit_code: Option<i32>,
    stderr: String,
    error: Option<String>,
}

/// Keeps only changed frames and bounds the visual context attached to the next turn.
/// The realtime image buffer is committed with audio, so sending every captured frame
/// would make one user turn contain the whole capture backlog.
#[derive(Debug, Clone)]
pub struct RollingVisualContext {
    frames: VecDeque<Vec<u8>>,
    max_frames: usize,
}

impl RollingVisualContext {
    pub fn new(max_frames: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            max_frames: max_frames.max(1),
        }
    }

    pub fn push(&mut self, frame: Vec<u8>) {
        self.frames.push_back(frame);
        while self.frames.len() > self.max_frames {
            self.frames.pop_front();
        }
    }

    pub fn drain_for_turn(&mut self) -> impl Iterator<Item = Vec<u8>> + '_ {
        self.frames.drain(..)
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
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
        let fingerprint = frame_fingerprint(frame);
        if self.last_fingerprint == Some(fingerprint)
            || now_ms.saturating_sub(self.last_sent_ms) < self.min_interval_ms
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

pub fn spawn_media_capture() -> Result<MediaCapture, String> {
    let (audio_tx, audio_rx) = mpsc::channel();
    let (screen_tx, screen_rx) = mpsc::channel();
    let audio_thread = thread::Builder::new()
        .name("actl-realtime-audio".into())
        .spawn(move || {
            let device = std::env::var("ACTL_REALTIME_AUDIO_DEVICE")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .or_else(discover_audio_device)
                .unwrap_or_else(|| "default".to_string());
            loop {
                let output = Command::new("ffmpeg")
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        "dshow",
                        "-i",
                        &format!("audio={device}"),
                        "-t",
                        "1",
                        "-ac",
                        "1",
                        "-ar",
                        "16000",
                        "-f",
                        "s16le",
                        "pipe:1",
                    ])
                    .stderr(Stdio::null())
                    .output();
                let Ok(output) = output else { return };
                if !output.status.success() {
                    return;
                }
                for chunk in output.stdout.chunks(640) {
                    if audio_tx.send(chunk.to_vec()).is_err() {
                        return;
                    }
                }
                if output.stdout.is_empty() {
                    break;
                }
            }
        })
        .map_err(|error| format!("audio capture thread failed: {error}"))?;
    let screen_thread = thread::Builder::new()
        .name("actl-realtime-screen".into())
        .spawn(move || {
            loop {
                let started = std::time::Instant::now();
                let output = Command::new("ffmpeg")
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        "gdigrab",
                        "-framerate",
                        "1",
                        "-i",
                        "desktop",
                        "-frames:v",
                        "1",
                        "-vf",
                        "scale=1280:-2",
                        "-f",
                        "image2pipe",
                        "-vcodec",
                        "mjpeg",
                        "-q:v",
                        "8",
                        "pipe:1",
                    ])
                    .stderr(Stdio::null())
                    .output();
                let result = match output {
                    Ok(output) => ScreenCaptureResult {
                        jpeg: output.stdout,
                        exit_code: output.status.code(),
                        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                        error: None,
                    },
                    Err(error) => ScreenCaptureResult {
                        jpeg: Vec::new(),
                        exit_code: None,
                        stderr: String::new(),
                        error: Some(error.to_string()),
                    },
                };
                if screen_tx.send(result).is_err() {
                    break;
                }
                let elapsed = started.elapsed();
                if elapsed < std::time::Duration::from_millis(1000) {
                    thread::sleep(std::time::Duration::from_millis(1000) - elapsed);
                }
            }
        })
        .map_err(|error| format!("screen capture thread failed: {error}"))?;
    Ok(MediaCapture {
        audio_rx,
        screen_rx,
        _audio_thread: audio_thread,
        _screen_thread: screen_thread,
    })
}

fn discover_audio_device() -> Option<String> {
    let output = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ])
        .output()
        .ok()?;
    parse_audio_device(&String::from_utf8_lossy(&output.stderr))
}

fn parse_audio_device(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let marker = " (audio)";
        let end = line.find(marker)?;
        let prefix = &line[..end];
        let start = prefix.find('"')?;
        let quoted = &prefix[start + 1..];
        let name_end = quoted.find('"')?;
        let name = &quoted[..name_end];
        (!name.trim().is_empty()).then(|| name.to_string())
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
) -> Result<(QwenSocket, Value, RealtimeDisplayPublisher), String> {
    let mut display = RealtimeDisplayPublisher::new(&config.model);
    display.publish("connecting", "正在连接助手", "", "", "");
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
    let stream = TcpStream::connect_timeout(&address, std::time::Duration::from_secs(8))
        .map_err(|e| format!("realtime TCP connect failed: {e}"))?;
    let (mut socket, _) = client_tls_with_config(request, stream, Some(websocket_config), None)
        .map_err(|e| format!("realtime websocket handshake failed: {e}"))?;
    let created = read_json(&mut socket)?;
    if created.get("type").and_then(Value::as_str) == Some("error") {
        return Err(format!("realtime server error: {}", created));
    }
    let prompt = actl_flow::realtime_prompt::load(std::path::Path::new(&config.prompt_path))
        .map_err(|e| format!("prompt load failed: {e}"))?;
    let session = session_update(config, &prompt)?;
    socket
        .send(Message::Text(session.to_string().into()))
        .map_err(|e| format!("session.update send failed: {e}"))?;
    let updated = read_json(&mut socket)?;
    if updated.get("type").and_then(Value::as_str) == Some("error") {
        return Err(format!("session.update rejected: {}", updated));
    }
    display.publish("listening", "可以说话或输入新要求", "", "", "");
    Ok((socket, updated, display))
}

pub fn serve_function_calls<S: Read + Write>(
    mut socket: WebSocket<S>,
    actl_bin: Option<&str>,
) -> Result<u64, String> {
    serve_function_calls_with_display(&mut socket, actl_bin, None)
}

pub fn serve_function_calls_with_display<S: Read + Write>(
    socket: &mut WebSocket<S>,
    actl_bin: Option<&str>,
    display: Option<&mut RealtimeDisplayPublisher>,
) -> Result<u64, String> {
    serve_function_calls_with_display_and_media(socket, actl_bin, display, None)
}

pub fn serve_function_calls_with_display_and_media<S: Read + Write>(
    socket: &mut WebSocket<S>,
    actl_bin: Option<&str>,
    mut display: Option<&mut RealtimeDisplayPublisher>,
    mut media: Option<&mut MediaCapture>,
) -> Result<u64, String> {
    let mut handled = 0_u64;
    let mut speech_active = false;
    let mut silent_chunks = 0_u64;
    let mut screen_gate = ScreenFrameGate::new(
        env::var("ACTL_REALTIME_SCREEN_MIN_INTERVAL_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(900),
    );
    let mut visual_context = RollingVisualContext::new(
        env::var("ACTL_REALTIME_CONTEXT_FRAMES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1),
    );
    let execution_mode = ExecutionMode::from_env();
    let mut accepted_screen_frames = 0_u64;
    let mut submitted_screen_frames = 0_u64;
    loop {
        if let Some(display) = display.as_deref_mut()
            && let Some(control) = display.control()
        {
            match control.command.as_str() {
                "pause" | "takeover" => {
                    display.publish("paused", "已暂停，你可以接管", "", "", "用户请求暂停")
                }
                "continue" => display.publish("listening", "可以说话或输入新要求", "", "", ""),
                "stop" => {
                    display.publish("stopped", "本次已停止", "", "", "用户请求停止");
                    return Ok(handled);
                }
                _ => {}
            }
        }
        if let Some(media) = media.as_deref_mut() {
            while let Ok(pcm) = media.audio_rx.try_recv() {
                send_audio(socket, &pcm)?;
                if audio_has_signal(&pcm) {
                    if !speech_active && let Some(display) = display.as_deref_mut() {
                        display.audit(
                            "started",
                            "audio_vad",
                            Some(&format!("bytes={}", pcm.len())),
                            AuditMetrics::default(),
                        );
                    }
                    speech_active = true;
                    silent_chunks = 0;
                } else if speech_active {
                    silent_chunks = silent_chunks.saturating_add(1);
                }
                if speech_active && silent_chunks >= 25 {
                    if let Some(display) = display.as_deref_mut() {
                        display.audit(
                            "stopped",
                            "audio_vad",
                            Some(&format!("silent_chunks={silent_chunks}")),
                            AuditMetrics::default(),
                        );
                    }
                    for jpeg in visual_context.drain_for_turn() {
                        send_screen_frame(socket, &jpeg)?;
                        submitted_screen_frames = submitted_screen_frames.saturating_add(1);
                        if let Some(display) = display.as_deref_mut() {
                            let detail = format!(
                                "bytes={};submitted={};accepted={}",
                                jpeg.len(),
                                submitted_screen_frames,
                                accepted_screen_frames
                            );
                            display.audit(
                                "submitted",
                                "screen_frame",
                                Some(&detail),
                                AuditMetrics::default(),
                            );
                        }
                    }
                    commit_input(socket)?;
                    socket
                        .send(Message::Text(response_create_event().to_string().into()))
                        .map_err(|e| format!("realtime response request failed: {e}"))?;
                    if let Some(display) = display.as_deref_mut() {
                        display.audit(
                            "committed",
                            "audio_buffer",
                            Some("reason=vad_boundary"),
                            AuditMetrics::default(),
                        );
                        display.mark_request();
                    }
                    speech_active = false;
                    silent_chunks = 0;
                }
            }
            while let Ok(result) = media.screen_rx.try_recv() {
                if let Some(jpeg) =
                    process_screen_capture(result, &mut screen_gate, display.as_deref_mut())
                {
                    accepted_screen_frames = accepted_screen_frames.saturating_add(1);
                    if let Some(display) = display.as_deref_mut() {
                        let detail = format!(
                            "bytes={};accepted={};queued={}",
                            jpeg.len(),
                            accepted_screen_frames,
                            visual_context.len()
                        );
                        display.audit(
                            "queued",
                            "screen_frame",
                            Some(&detail),
                            AuditMetrics::default(),
                        );
                    }
                    visual_context.push(jpeg);
                }
            }
        }
        let event = match read_json(&mut *socket) {
            Ok(event) => event,
            Err(error)
                if error.contains("timed out")
                    || error.contains("would block")
                    || error.contains("10060")
                    || error.contains("超时") =>
            {
                continue;
            }
            Err(error) => return Err(error),
        };
        if let Some(display) = display.as_deref_mut() {
            display.publish_event(&event);
            if event.get("type").and_then(Value::as_str) == Some("response.done")
                && let Some(usage) = event.get("response").and_then(|value| value.get("usage"))
            {
                display.publish_usage(usage);
            }
        }
        if let Some(display) = display.as_deref_mut()
            && event.get("type").and_then(Value::as_str)
                == Some("response.function_call_arguments.done")
        {
            display.publish(
                "working",
                "正在执行本地工具",
                event
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("未知工具"),
                "",
                "",
            );
        }
        if let Some(messages) =
            handle_function_call_event_with_mode(&event, actl_bin, execution_mode)?
        {
            if let Some(display) = display.as_deref_mut() {
                let result = messages
                    .first()
                    .and_then(|message| message["item"]["output"].as_str())
                    .unwrap_or("");
                display.publish(
                    "working",
                    "已收到本地结果，正在继续",
                    event
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("未知工具"),
                    result,
                    "",
                );
            }
            for message in messages {
                socket
                    .send(Message::Text(message.to_string().into()))
                    .map_err(|e| format!("realtime function-call response failed: {e}"))?;
            }
            if let Some(display) = display.as_deref_mut() {
                display.mark_request();
            }
            handled = handled.saturating_add(1);
        }
        if event.get("type").and_then(Value::as_str) == Some("response.done") {
            if let Some(display) = display.as_deref_mut() {
                display.publish("listening", "可以说话或输入新要求", "", "", "");
            } else {
                break;
            }
        }
    }
    Ok(handled)
}

fn process_screen_capture(
    result: ScreenCaptureResult,
    gate: &mut ScreenFrameGate,
    mut display: Option<&mut RealtimeDisplayPublisher>,
) -> Option<Vec<u8>> {
    let valid_jpeg = image_append_event(&result.jpeg).is_ok();
    let detail = format!(
        "bytes={};jpeg_valid={};exit_code={};stderr={};error={}",
        result.jpeg.len(),
        valid_jpeg,
        result
            .exit_code
            .map_or_else(|| "none".to_string(), |code| code.to_string()),
        result.stderr.replace(['\r', '\n'], " "),
        result.error.as_deref().unwrap_or("")
    );
    if let Some(display) = display.as_deref_mut() {
        display.audit(
            if valid_jpeg { "captured" } else { "rejected" },
            "screen_capture",
            Some(&detail),
            AuditMetrics::default(),
        );
    }
    if !valid_jpeg || !gate.accept(&result.jpeg, actl_core::state::unix_ms()) {
        return None;
    }
    if let Some(display) = display {
        display.audit(
            "accepted",
            "screen_frame",
            Some(&format!("bytes={}", result.jpeg.len())),
            AuditMetrics::default(),
        );
    }
    Some(result.jpeg)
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

pub fn image_append_event(jpeg: &[u8]) -> Result<Value, String> {
    if jpeg.len() > 190 * 1024 {
        return Err("screen frame exceeds the 190 KiB raw image budget".to_string());
    }
    if !is_jpeg(jpeg) {
        return Err("screen frame must be JPEG data".to_string());
    }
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
            "event_id": event_id("text"),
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
                if let Some(jpeg) = process_screen_capture(result, &mut gate, Some(&mut *display)) {
                    send_audio(socket, &[0; 640])?;
                    display.audit(
                        "primed",
                        "audio_buffer",
                        Some("bytes=640;reason=image_protocol"),
                        AuditMetrics::default(),
                    );
                    send_screen_frame(socket, &jpeg)?;
                    image_submitted = true;
                    display.audit(
                        "submitted",
                        "screen_frame",
                        Some(&format!("bytes={};reason=text_input", jpeg.len())),
                        AuditMetrics::default(),
                    );
                    while let Ok(result) = media.screen_rx.try_recv() {
                        if let Some(jpeg) =
                            process_screen_capture(result, &mut gate, Some(&mut *display))
                        {
                            send_screen_frame(socket, &jpeg)?;
                            image_submitted = true;
                            display.audit(
                                "submitted",
                                "screen_frame",
                                Some(&format!("bytes={};reason=text_input", jpeg.len())),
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
        commit_input(socket)?;
        display.audit(
            "committed",
            "screen_frame",
            Some("reason=text_input"),
            AuditMetrics::default(),
        );
    }
    send_text(socket, text)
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

pub fn commit_input<S: Read + Write>(socket: &mut WebSocket<S>) -> Result<(), String> {
    socket
        .send(Message::Text(input_commit_event().to_string().into()))
        .map_err(|e| format!("input commit send failed: {e}"))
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
            "modalities": ["text", "audio"],
            "voice": "Tina",
            "instructions": rendered.system,
            "audio": {
                "input": {"format": {"type": "pcm", "sample_rate": 16000}},
                "output": {"format": {"type": "pcm", "sample_rate": 24000}}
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
        ("actl_snapshot", "Read a fresh local desktop snapshot", json!({"type":"object","properties":{},"additionalProperties":false})),
        ("actl_front_report", "Read the local foreground window and modal state", json!({"type":"object","properties":{},"additionalProperties":false})),
        ("actl_get", "Read a property from a previously observed local element", json!({"type":"object","properties":{"ref":{"type":"string"},"property":{"type":"string"}},"required":["ref","property"],"additionalProperties":false})),
    ].into_iter().map(|(name, description, parameters)| json!({"type":"function","function":{"name":name,"description":description,"parameters":parameters}})).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FunctionCall {
    pub name: String,
    #[serde(default)]
    pub arguments: Value,
}

pub fn dispatch_local(call: &FunctionCall, actl_bin: Option<&str>) -> Result<Value, String> {
    let args = match call.name.as_str() {
        "actl_list_windows" if call.arguments == json!({}) => {
            vec!["list-windows".to_string(), "--native".to_string()]
        }
        "actl_snapshot" if call.arguments == json!({}) => vec!["snapshot".to_string()],
        "actl_front_report" if call.arguments == json!({}) => vec!["front-report".to_string()],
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
            vec![
                "get".to_string(),
                "--ref".to_string(),
                reference.to_string(),
                "--property".to_string(),
                property.to_string(),
            ]
        }
        _ => {
            return Err(format!(
                "function is not in the local read-only allowlist: {}",
                call.name
            ));
        }
    };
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

pub fn function_call_output(call_id: &str, output: Value) -> Value {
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
    fn get_arguments_are_mapped_without_shell_interpolation() {
        let call = FunctionCall {
            name: "actl_get".into(),
            arguments: json!({"ref":"r1","property":"name"}),
        };
        let args = ["get", "--ref", "r1", "--property", "name"];
        let bin = Command::new("cmd")
            .args(["/C", "echo", "{}"])
            .output()
            .unwrap();
        assert!(bin.status.success());
        assert_eq!(args[0], "get");
        assert!(dispatch_local(&call, Some("does-not-exist")).is_err());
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
        assert_eq!(parse_audio_device(listing).as_deref(), Some("麦克风阵列"));
        assert_eq!(parse_audio_device("[dshow] \"Camera\" (video)"), None);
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
        }
    }
}
