use actl_realtime::{
    NotepadTrial, RealtimeConfig, WindowSession, connect_qwen, send_text_with_media, serve_session,
    serve_text_session, set_read_timeout, spawn_media,
};
use serde_json::json;
use std::{
    io::{BufRead, Read},
    sync::mpsc,
};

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
    let paths = actl_core::state::SignalPaths::default();
    std::fs::create_dir_all(&paths.dir).map_err(|e| format!("session state directory: {e}"))?;
    let lease = std::fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.dir.join("realtime.lock"))
        .map_err(|e| format!("session lock: {e}"))?;
    lease
        .try_lock()
        .map_err(|e| format!("Realtime session already running or lock unavailable: {e}"))?;
    let args: Vec<_> = std::env::args().collect();
    let has = |flag| args.iter().any(|arg| arg == flag);
    let connect_only = has("--connect-only");
    let text_stdin = has("--text-stdin");
    if text_stdin
        && (connect_only
            || has("--capture-media")
            || std::env::var_os("ACTL_REALTIME_TEXT").is_some()
            || std::env::var_os("ACTL_REALTIME_NOTEPAD_HWND").is_some())
    {
        return Err("--text-stdin requires a standalone text-only session".into());
    }
    let notepad = match std::env::var("ACTL_REALTIME_NOTEPAD_HWND") {
        Ok(hwnd) if !connect_only => Some(NotepadTrial::bind(&hwnd)?),
        Err(std::env::VarError::NotUnicode(_)) if !connect_only => {
            return Err("ACTL_REALTIME_NOTEPAD_HWND must be a Unicode window handle".into());
        }
        _ => None,
    };
    let window_session = if connect_only || text_stdin {
        None
    } else {
        WindowSession::from_companion()
    };
    let (mut socket, updated, mut display) = connect_qwen(
        &config,
        notepad.is_some(),
        window_session.as_ref().map(WindowSession::id),
    )?;
    let base = json!({"url":config.url,"model":config.model,"server_event_type":updated.get("type").cloned().unwrap_or(serde_json::Value::Null)});
    if connect_only {
        display.publish("done", "连接测试完成", "", "", "");
        display.finish("completed", "mode=connect_only");
        return Ok(base);
    }
    let mut phase = "socket_timeout";
    let outcome = (|| {
        set_read_timeout(&mut socket, std::time::Duration::from_millis(50))?;
        if text_stdin {
            phase = "text_session";
            return serve_text_session(
                &mut socket,
                std::env::var("ACTL_BIN").ok().as_deref(),
                &mut display,
                text_input(),
            );
        }
        phase = "media_start";
        let mut media = if std::env::args().any(|arg| arg == "--capture-media") {
            Some(spawn_media(
                !std::env::args().any(|arg| arg == "--mic-only"),
            )?)
        } else {
            None
        };
        phase = "initial_input";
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
        phase = "session";
        serve_session(
            &mut socket,
            std::env::var("ACTL_BIN").ok().as_deref(),
            Some(&mut display),
            media,
            notepad,
            window_session,
        )
    })();
    let handled = match outcome {
        Ok(handled) => {
            display.finish("completed", &format!("function_calls_handled={handled}"));
            handled
        }
        Err(error) => {
            display.fail();
            display.finish("failed", &format!("phase={phase}"));
            return Err(error);
        }
    };
    Ok(
        json!({"url":config.url,"model":config.model,"server_event_type":updated.get("type").cloned().unwrap_or(serde_json::Value::Null),"function_calls_handled":handled}),
    )
}

fn text_input() -> mpsc::Receiver<Result<String, String>> {
    let (sender, receiver) = mpsc::sync_channel(8);
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        loop {
            let mut line = Vec::new();
            let value = match stdin.by_ref().take(4097).read_until(b'\n', &mut line) {
                Ok(0) => break,
                Ok(_) if line.len() > 4096 => Err("text input exceeds 4096 bytes per line".into()),
                Ok(_) => String::from_utf8(line).map_err(|_| "text input must be UTF-8".into()),
                Err(error) => Err(format!("text input read failed: {error}")),
            };
            let failed = value.is_err();
            if sender.send(value).is_err() || failed {
                break;
            }
        }
    });
    receiver
}
