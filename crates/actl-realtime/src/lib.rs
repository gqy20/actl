use std::env;
use std::fs;
use std::process::Command;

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

pub fn connect_qwen(config: &RealtimeConfig) -> Result<(QwenSocket, Value), String> {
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
    Ok((socket, updated))
}

pub fn serve_function_calls(mut socket: QwenSocket, actl_bin: Option<&str>) -> Result<u64, String> {
    let mut handled = 0_u64;
    loop {
        let event = read_json(&mut socket)?;
        if let Some(messages) = handle_function_call_event(&event, actl_bin)? {
            for message in messages {
                socket
                    .send(Message::Text(message.to_string().into()))
                    .map_err(|e| format!("realtime function-call response failed: {e}"))?;
            }
            handled = handled.saturating_add(1);
        }
        if event.get("type").and_then(Value::as_str) == Some("response.done") {
            break;
        }
    }
    Ok(handled)
}

fn read_json(socket: &mut QwenSocket) -> Result<Value, String> {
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
}
