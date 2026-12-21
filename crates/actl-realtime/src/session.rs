use super::*;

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
    display: Option<&mut RealtimeDisplayPublisher>,
    media: Option<MediaCapture>,
) -> Result<u64, String> {
    serve_session(socket, actl_bin, display, media, None, None)
}

pub fn serve_session<S: Read + Write>(
    socket: &mut WebSocket<S>,
    actl_bin: Option<&str>,
    mut display: Option<&mut RealtimeDisplayPublisher>,
    mut media: Option<MediaCapture>,
    mut notepad: Option<NotepadTrial>,
    window_session: Option<WindowSession>,
) -> Result<u64, String> {
    let mut handled = 0_u64;
    let capture_enabled = media.is_some();
    let mut screen_enabled = media.as_ref().is_some_and(|capture| capture.screen_enabled);
    let mut paused = false;
    let mut audio_ready = false;
    let mut response_active = false;
    let mut discarded = false;
    let mut caption_dirty = false;
    let mut last_caption = std::time::Instant::now();
    let mut playback = None::<playback::Playback>;
    let mut playback_available = capture_enabled;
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
    let mut pending_write: Option<notepad::PendingWrite> = None;
    let mut post_action_since = None::<std::time::Instant>;
    let mut post_action_frame = None;
    let mut last_shared_frame = None;
    if let Some(display) = display.as_deref_mut()
        && capture_enabled
    {
        display.state.screen_enabled = Some(screen_enabled);
        display.publish("media_starting", "正在开启麦克风", "", "", "");
    }
    loop {
        if let Some(display) = display.as_deref_mut()
            && let Some(control) = display.control()
        {
            let now = actl_core::state::unix_ms();
            display.audit(
                "received",
                "session_control",
                Some(&control.command),
                AuditMetrics {
                    latency_ms: now.saturating_sub(control.requested_ms),
                    ..Default::default()
                },
            );
            match control.command.as_str() {
                "pause" | "takeover" if !paused => {
                    paused = true;
                    last_shared_frame = None;
                    if let Some(window_session) = &window_session {
                        window_session.invalidate_observation();
                    }
                    notepad.take();
                    playback.take();
                    drop(media.take());
                    drop(visual_context.drain_for_turn());
                    audio_ready = false;
                    speech_active = false;
                    silent_chunks = 0;
                    discarded = response_active;
                    if let Some(write) = pending_write.as_ref() {
                        write.cancel();
                    }
                    if response_active {
                        send_control(socket, "response.cancel")?;
                    }
                    send_control(socket, "input_audio_buffer.clear")?;
                    display.publish("paused", "已暂停", "", "", "麦克风和屏幕采集已停止");
                }
                "continue" if paused => {
                    paused = false;
                    if capture_enabled {
                        media = Some(spawn_media(screen_enabled)?);
                        display.publish("media_starting", "正在恢复会话", "", "", "");
                    } else {
                        display.publish("connected", "连接已建立", "", "", "");
                    }
                }
                "screen_on" | "screen_off" if capture_enabled && !paused => {
                    let next = control.command == "screen_on";
                    if next != screen_enabled {
                        last_shared_frame = None;
                        if let Some(window_session) = &window_session {
                            window_session.invalidate_observation();
                        }
                        if !next
                            && let Some(write) = pending_write
                                .as_ref()
                                .filter(|write| write.tool == interaction::INTERACT)
                        {
                            write.cancel();
                        }
                        drop(media.take());
                        drop(visual_context.drain_for_turn());
                        screen_enabled = next;
                        media = Some(spawn_media(screen_enabled)?);
                        display.state.screen_enabled = Some(screen_enabled);
                        display.heartbeat();
                    }
                }
                "stop" => {
                    display.publish("stopping", "正在停止", "", "", "");
                    if let Some(write) = pending_write.take() {
                        let _ = write.complete(true, display);
                    }
                    playback.take();
                    drop(media.take());
                    display.state.caption.clear();
                    display.state.screen_enabled = None;
                    display.publish("stopped", "本次已停止", "", "", "用户请求停止");
                    return Ok(handled);
                }
                _ => {}
            }
        }
        if screen_enabled
            && let Some(write) = pending_write.as_ref()
            && write.tool == interaction::INTERACT
            && write.ready()
            && !write.cancelled()
        {
            post_action_since.get_or_insert_with(std::time::Instant::now);
        }
        if let Some(display) = display.as_deref_mut()
            && ((caption_dirty && last_caption.elapsed().as_millis() >= 100)
                || actl_core::state::unix_ms().saturating_sub(display.state.updated_ms) >= 10_000)
        {
            display.heartbeat();
            caption_dirty = false;
            last_caption = std::time::Instant::now();
        }
        if playback.as_mut().is_some_and(playback::Playback::exited) {
            playback.take();
            if !response_active
                && !paused
                && !speech_active
                && let Some(display) = display.as_deref_mut()
                && display.state.stage == "正在播放"
            {
                display.publish("listening", "等待输入", "", "", "");
            }
        }
        if let Some(media) = media.as_mut() {
            if let Some(display) = display.as_deref_mut() {
                display.audit_media_diagnostics(&media.diagnostic_rx);
            }
            for pcm in media.audio_rx.try_iter().take(64) {
                if !audio_ready {
                    audio_ready = true;
                    if let Some(display) = display.as_deref_mut() {
                        display.audit(
                            "received",
                            "first_audio_chunk",
                            Some("pcm=16k_mono"),
                            AuditMetrics {
                                latency_ms: actl_core::state::unix_ms()
                                    .saturating_sub(display.state.updated_ms),
                                ..Default::default()
                            },
                        );
                        display.publish("listening", "可以说话", "", "", "");
                    }
                }
                send_audio(socket, &pcm)?;
                if audio_has_signal(&pcm) {
                    if !speech_active && let Some(display) = display.as_deref_mut() {
                        playback.take();
                        if let Some(window_session) = &window_session {
                            window_session.invalidate_observation();
                        }
                        if let Some(write) = pending_write.as_ref() {
                            write.cancel();
                        }
                        if response_active && !discarded {
                            send_control(socket, "response.cancel")?;
                            discarded = true;
                        }
                        display.publish("hearing", "正在收音", "", "", "");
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
                        last_shared_frame = Some(std::time::Instant::now());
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
                        display.publish("thinking", "等待回答", "", "", "");
                    }
                    speech_active = false;
                    silent_chunks = 0;
                }
            }
            while let Ok(result) = media.screen_rx.try_recv() {
                if post_action_frame.is_none()
                    && post_action_since.is_some_and(|since| result.started >= since)
                    && result.exit_code == Some(0)
                    && image_append_event(&result.jpeg).is_ok()
                {
                    post_action_frame = Some(result.jpeg);
                    continue;
                }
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
        if pending_write.as_ref().is_some_and(|write| {
            write.ready()
                && (write.cancelled()
                    || (!response_active
                        && !speech_active
                        && (!screen_enabled
                            || post_action_since
                                .is_none_or(|since| since.elapsed().as_millis() >= 1200)
                            || post_action_frame.is_some())))
        }) && let Some(write) = pending_write.take()
            && let Some(display) = display.as_deref_mut()
        {
            let tool = write.tool;
            let cancelled = write.cancelled();
            let output = write.complete(cancelled, display);
            let result = output["item"]["output"]
                .as_str()
                .and_then(|json| serde_json::from_str::<Value>(json).ok())
                .unwrap_or_default();
            let review = result["code"] == "NEEDS_REVIEW";
            post_action_since = None;
            let post_frame = post_action_frame.take();
            if !cancelled {
                let summary =
                    json!({"ok":result["ok"],"code":result["code"],"verified":result["verified"]});
                display.publish(
                    "working",
                    if review {
                        "等待核对"
                    } else {
                        "已收到操作结果"
                    },
                    tool,
                    &summary.to_string(),
                    if review {
                        "请检查目标或应用提示"
                    } else {
                        ""
                    },
                );
            }
            send_event(socket, output)?;
            if !cancelled {
                if screen_enabled && let Some(jpeg) = post_frame {
                    send_audio(socket, &[0; 640])?;
                    send_screen_frame(socket, &jpeg)?;
                    commit_input(socket)?;
                    last_shared_frame = Some(std::time::Instant::now());
                    display.audit(
                        "submitted",
                        "screen_frame",
                        Some("reason=post_action"),
                        AuditMetrics::default(),
                    );
                }
                send_control(socket, "response.create")?;
                display.mark_request();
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
            Err(error) => {
                if let Some(write) = pending_write.take()
                    && let Some(display) = display.as_deref_mut()
                {
                    let _ = write.complete(true, display);
                }
                return Err(error);
            }
        };
        let kind = event["type"].as_str().unwrap_or_default();
        if kind == "response.done" {
            response_active = false;
            if let Some(player) = playback.as_mut() {
                player.finish();
            }
            if paused || discarded {
                discarded = false;
                continue;
            }
        }
        if kind == "response.created" {
            response_active = true;
        }
        if paused || discarded {
            continue;
        }
        if speech_active && kind == "response.function_call_arguments.done" {
            continue;
        }
        if playback_available
            && kind == "response.audio.delta"
            && let Some(delta) = event["delta"].as_str()
        {
            let result = (|| {
                if playback.is_none() {
                    playback = Some(playback::Playback::start()?);
                }
                playback
                    .as_ref()
                    .ok_or("playback unavailable")?
                    .enqueue(delta)
            })();
            if let Err(error) = result {
                playback.take();
                playback_available = false;
                if let Some(display) = display.as_deref_mut() {
                    display.audit(
                        "failed",
                        "audio_playback",
                        Some(&error),
                        AuditMetrics::default(),
                    );
                    display.state.feedback = "语音播放不可用，仍可查看字幕。".into();
                    display.heartbeat();
                }
            }
        }
        if let Some(display) = display.as_deref_mut() {
            display.publish_event(&event);
            if kind == "response.created" {
                display.state.caption.clear();
            }
            if matches!(
                kind,
                "response.audio_transcript.delta" | "response.text.delta"
            ) && let Some(delta) = event["delta"].as_str()
            {
                if display.state.caption.is_empty() {
                    display.audit(
                        "received",
                        "first_response",
                        Some(kind),
                        AuditMetrics {
                            latency_ms: display.request_started_ms.map_or(0, |start| {
                                actl_core::state::unix_ms().saturating_sub(start)
                            }),
                            ..Default::default()
                        },
                    );
                    let feedback = display.state.feedback.clone();
                    display.publish("answering", "正在回答", "", "", &feedback);
                }
                let remaining = 4000_usize.saturating_sub(display.state.caption.len());
                let mut end = remaining.min(delta.len());
                while !delta.is_char_boundary(end) {
                    end -= 1;
                }
                display.state.caption.push_str(&delta[..end]);
                caption_dirty = true;
            }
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
                match event["name"].as_str() {
                    Some("actl_list_windows") => "正在查看打开的窗口",
                    Some("actl_snapshot" | "actl_front_report") => "正在读取当前窗口",
                    Some("actl_get") => "正在读取界面元素",
                    Some(notepad::TOOL) => "准备写入记事本",
                    Some(window_actions::OPEN) => "正在打开应用",
                    Some(window_actions::FOCUS) => "正在切换窗口",
                    Some(window_actions::CLOSE) => "正在关闭窗口",
                    Some(interaction::INSPECT) => "正在读取当前窗口",
                    Some(interaction::INTERACT) => "正在操作当前窗口",
                    _ => "正在处理工具请求",
                },
                event
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("未知工具"),
                "",
                "",
            );
        }
        let window_action = event["name"].as_str().and_then(window_actions::action);
        if kind == "response.function_call_arguments.done"
            && (event["name"] == notepad::TOOL
                || pending_write.is_some()
                || window_action.is_some())
        {
            if pending_write.is_some() {
                let call_id = event["call_id"]
                    .as_str()
                    .ok_or("function call is missing call_id")?;
                send_event(
                    socket,
                    function_call_output(call_id, json!({"ok":false,"code":"WRITE_PENDING"})),
                )?;
            } else {
                let started = if let Some(tool) = window_action {
                    let call_id = event["call_id"]
                        .as_str()
                        .ok_or("function call is missing call_id")?;
                    match window_session.as_ref().filter(|scope| {
                        display
                            .as_deref()
                            .is_some_and(|display| display.session_id() == scope.id())
                    }) {
                        Some(scope) => scope.start(
                            tool,
                            &event,
                            call_id,
                            screen_enabled
                                && last_shared_frame
                                    .is_some_and(|seen| seen.elapsed().as_secs() < 8),
                        ),
                        None => Err(function_call_output(
                            call_id,
                            notepad::rejected("WINDOW_SESSION_UNAVAILABLE"),
                        )),
                    }
                } else {
                    notepad::start(
                        &event,
                        &mut notepad,
                        display.as_deref().map(RealtimeDisplayPublisher::session_id),
                    )?
                };
                match started {
                    Ok(write) => pending_write = Some(write),
                    Err(output) => {
                        send_event(socket, output)?;
                        send_control(socket, "response.create")?;
                    }
                }
            }
            handled = handled.saturating_add(1);
            continue;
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
                send_event(socket, message)?;
            }
            if let Some(display) = display.as_deref_mut() {
                display.mark_request();
            }
            handled = handled.saturating_add(1);
        }
        if event.get("type").and_then(Value::as_str) == Some("response.done") {
            if let Some(display) = display.as_deref_mut() {
                if !speech_active && pending_write.is_none() {
                    if playback.is_some() {
                        display.publish("answering", "正在播放", "", "", "");
                    } else {
                        display.publish("listening", "等待输入", "", "", "");
                    }
                }
            } else {
                break;
            }
        }
    }
    Ok(handled)
}

fn send_control<S: Read + Write>(socket: &mut WebSocket<S>, kind: &str) -> Result<(), String> {
    socket
        .send(Message::Text(json!({"type":kind}).to_string().into()))
        .map_err(|error| format!("realtime {kind} send failed: {error}"))
}

fn send_event<S: Read + Write>(socket: &mut WebSocket<S>, event: Value) -> Result<(), String> {
    socket
        .send(Message::Text(event.to_string().into()))
        .map_err(|e| format!("realtime function-call response failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Duration;

    #[test]
    fn websocket_cannot_launch_an_app_without_a_window_session() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            send_event(
                &mut socket,
                json!({
                    "type":"response.function_call_arguments.done","call_id":"open-1",
                    "name":window_actions::OPEN,"arguments":"{\"app\":\"Calculator\"}"
                }),
            )
            .unwrap();
            let output = read_json(&mut socket).unwrap();
            assert_eq!(output["item"]["call_id"], "open-1");
            let result: Value =
                serde_json::from_str(output["item"]["output"].as_str().unwrap()).unwrap();
            assert_eq!(result["code"], "WINDOW_SESSION_UNAVAILABLE");
            assert_eq!(read_json(&mut socket).unwrap()["type"], "response.create");
            send_event(&mut socket, json!({"type":"response.done"})).unwrap();
        });
        let (socket, _) = tungstenite::connect(format!("ws://{address}")).unwrap();
        assert_eq!(
            serve_function_calls(socket, Some("must-not-launch")).unwrap(),
            1
        );
        server.join().unwrap();
    }

    #[test]
    fn pause_discards_model_output_and_stop_is_terminal() {
        let root = env::temp_dir().join(event_id("actl-realtime-controls"));
        let paths = actl_core::state::SignalPaths::at(root.clone());
        let mut display = RealtimeDisplayPublisher::new("fixture");
        display.paths = paths.clone();
        let id = display.session_id().to_owned();
        paths.request_realtime(&id, "pause").unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            assert_eq!(
                read_json(&mut socket).unwrap()["type"],
                "input_audio_buffer.clear"
            );
            socket.send(Message::Text(json!({"type":"response.function_call_arguments.done", "call_id":"must-not-dispatch", "name":"actl_list_windows", "arguments":"{}"}).to_string().into())).unwrap();
            socket
                .send(Message::Text(
                    json!({"type":"response.audio_transcript.delta", "delta":"discard this"})
                        .to_string()
                        .into(),
                ))
                .unwrap();
            assert!(read_json(&mut socket).is_err());
            assert_eq!(paths.read_realtime().unwrap().status, "paused");
            paths.request_realtime(&id, "stop").unwrap();
            std::thread::park_timeout(Duration::from_millis(250));
        });
        let (mut socket, _) = tungstenite::connect(format!("ws://{address}")).unwrap();
        set_read_timeout(&mut socket, Duration::from_millis(40)).unwrap();
        let handled = serve_function_calls_with_display(
            &mut socket,
            Some("must-not-run"),
            Some(&mut display),
        )
        .unwrap();
        assert_eq!(handled, 0);
        assert!(display.state.caption.is_empty());
        assert!(!display.state.is_active());
        server.join().unwrap();
        fs::remove_dir_all(root).unwrap();
    }
}
