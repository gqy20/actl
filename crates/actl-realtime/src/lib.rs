use std::env;
use std::fs;
use std::io::{Read, Write};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use actl_flow::realtime_prompt::RealtimePrompt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest;
use tungstenite::{Message, WebSocket, connect, stream::MaybeTlsStream};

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
}

impl RealtimeDisplayPublisher {
    fn new(title: &str) -> Self {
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
            },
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
        if let Err(error) = self.paths.write_realtime(&self.state) {
            eprintln!("[actl-realtime] realtime display state unavailable: {error}");
        }
    }

    fn control(&self) -> Option<actl_core::realtime::RealtimeControl> {
        self.paths.take_realtime_control(&self.state.session_id)
    }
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

pub fn set_read_timeout(
    socket: &mut QwenSocket,
    timeout: std::time::Duration,
) -> Result<(), String> {
    let result = match socket.get_mut() {
        MaybeTlsStream::Plain(stream) => Some(stream.set_read_timeout(Some(timeout))),
        MaybeTlsStream::NativeTls(stream) => Some(stream.get_ref().set_read_timeout(Some(timeout))),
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
    let (mut socket, _) =
        connect(request).map_err(|e| format!("realtime websocket handshake failed: {e}"))?;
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
    mut display: Option<&mut RealtimeDisplayPublisher>,
) -> Result<u64, String> {
    let mut handled = 0_u64;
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
        let event = match read_json(&mut *socket) {
            Ok(event) => event,
            Err(error) if error.contains("timed out") || error.contains("would block") => continue,
            Err(error) => return Err(error),
        };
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
        if let Some(messages) = handle_function_call_event(&event, actl_bin)? {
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
    let output = match dispatch_local(
        &FunctionCall {
            name: name.to_string(),
            arguments,
        },
        actl_bin,
    ) {
        Ok(value) => value,
        Err(error) => json!({"ok":false,"error":error}),
    };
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
        assert_eq!(event["session"]["tools"].as_array().unwrap().len(), 3);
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
}
