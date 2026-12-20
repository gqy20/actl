use actl_realtime::{RealtimeConfig, connect_qwen, serve_function_calls};
use serde_json::json;

fn main() {
    let result = run();
    match result {
        Ok(data) => println!(
            "{}",
            json!({"ok":true,"command":"realtime-connect","data":data})
        ),
        Err(message) => {
            eprintln!("[actl-realtime] {message}");
            println!(
                "{}",
                json!({"ok":false,"command":"realtime-connect","error":{"code":"REALTIME_CONNECT_FAILED","message":message}})
            );
            std::process::exit(1);
        }
    }
}

fn run() -> Result<serde_json::Value, String> {
    let config = RealtimeConfig::from_env()?;
    let (socket, updated) = connect_qwen(&config)?;
    let base = json!({"url":config.url,"model":config.model,"server_event_type":updated.get("type").cloned().unwrap_or(serde_json::Value::Null)});
    if std::env::args().any(|arg| arg == "--connect-only") {
        return Ok(base);
    }
    let handled = serve_function_calls(socket, std::env::var("ACTL_BIN").ok().as_deref())?;
    Ok(
        json!({"url":config.url,"model":config.model,"server_event_type":updated.get("type").cloned().unwrap_or(serde_json::Value::Null),"function_calls_handled":handled}),
    )
}
