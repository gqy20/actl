use actl_realtime::{
    RealtimeConfig, connect_qwen, send_text_with_media,
    serve_function_calls_with_display_and_media, set_read_timeout, spawn_media_capture,
};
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
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let config = RealtimeConfig::from_env()?;
    let capture_enabled = std::env::args().any(|arg| arg == "--capture-media");
    let mut media = if capture_enabled {
        Some(spawn_media_capture()?)
    } else {
        None
    };
    let (mut socket, updated, mut display) = connect_qwen(&config)?;
    set_read_timeout(&mut socket, std::time::Duration::from_millis(250))?;
    let base = json!({"url":config.url,"model":config.model,"server_event_type":updated.get("type").cloned().unwrap_or(serde_json::Value::Null)});
    if std::env::args().any(|arg| arg == "--connect-only") {
        display.finish("completed", "mode=connect_only");
        return Ok(base);
    }
    if let Ok(text) = std::env::var("ACTL_REALTIME_TEXT")
        && !text.trim().is_empty()
    {
        if let Some(media) = media.as_mut() {
            send_text_with_media(&mut socket, &text, media, &mut display)?;
        } else {
            actl_realtime::send_text(&mut socket, &text)?;
        }
        display.mark_request();
    }
    let handled = match serve_function_calls_with_display_and_media(
        &mut socket,
        std::env::var("ACTL_BIN").ok().as_deref(),
        Some(&mut display),
        media.as_mut(),
    ) {
        Ok(handled) => {
            display.finish("completed", &format!("function_calls_handled={handled}"));
            handled
        }
        Err(error) => {
            display.finish("failed", &error);
            return Err(error);
        }
    };
    Ok(
        json!({"url":config.url,"model":config.model,"server_event_type":updated.get("type").cloned().unwrap_or(serde_json::Value::Null),"function_calls_handled":handled}),
    )
}
