use super::*;

const POST_ACTION_FRAME_WAIT: std::time::Duration = std::time::Duration::from_millis(1200);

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
    display: Option<&mut RealtimeDisplayPublisher>,
    media: Option<MediaCapture>,
    notepad: Option<NotepadTrial>,
    window_session: Option<WindowSession>,
) -> Result<u64, String> {
    let session = SessionResources {
        media,
        ..SessionResources::default()
    };
    serve(socket, actl_bin, display, session, notepad, window_session)
}

pub fn serve_text_session<S: Read + Write>(
    socket: &mut WebSocket<S>,
    actl_bin: Option<&str>,
    display: &mut RealtimeDisplayPublisher,
    input: mpsc::Receiver<Result<String, String>>,
) -> Result<u64, String> {
    let session = SessionResources {
        text_input: Some(input),
        ..SessionResources::default()
    };
    serve(socket, actl_bin, Some(display), session, None, None)
}

fn serve<S: Read + Write>(
    socket: &mut WebSocket<S>,
    actl_bin: Option<&str>,
    mut display: Option<&mut RealtimeDisplayPublisher>,
    mut session: SessionResources,
    notepad: Option<NotepadTrial>,
    window_session: Option<WindowSession>,
) -> Result<u64, String> {
    let outcome = run_session(
        socket,
        actl_bin,
        display.as_deref_mut(),
        &mut session,
        notepad,
        window_session,
    );
    if let Some(display) = display {
        session.finish(display);
    }
    outcome
}

#[derive(Default)]
struct SessionResources {
    media: Option<MediaCapture>,
    sent_audio: audio::SentAudio,
    observed_screen_frames: u64,
    accepted_screen_frames: u64,
    submitted_screen_frames: u64,
    pending_write: Option<notepad::PendingWrite>,
    text_input: Option<mpsc::Receiver<Result<String, String>>>,
    #[cfg(test)]
    fixture_dispatch: Option<FixtureDispatch>,
}

#[cfg(test)]
type FixtureDispatch = Box<dyn Fn(&Value) -> Option<notepad::PendingWrite>>;

fn run_session<S: Read + Write>(
    socket: &mut WebSocket<S>,
    actl_bin: Option<&str>,
    mut display: Option<&mut RealtimeDisplayPublisher>,
    session: &mut SessionResources,
    mut notepad: Option<NotepadTrial>,
    window_session: Option<WindowSession>,
) -> Result<u64, String> {
    let SessionResources {
        media,
        sent_audio,
        observed_screen_frames,
        accepted_screen_frames,
        submitted_screen_frames,
        pending_write,
        text_input,
        #[cfg(test)]
        fixture_dispatch,
    } = session;
    let mut text_closed = false;
    let text_deadline = text_input
        .as_ref()
        .map(|_| std::time::Instant::now() + std::time::Duration::from_secs(90));
    let mut handled = 0_u64;
    let capture_enabled = media.is_some();
    let mut screen_enabled = media.as_ref().is_some_and(|capture| capture.screen_enabled);
    let mut paused = false;
    let mut audio_ready = false;
    let mut response_active = display
        .as_deref()
        .is_some_and(RealtimeDisplayPublisher::request_pending);
    let mut needs_response = false;
    let mut wait_for_input = false;
    let mut discarded = false;
    let mut caption_dirty = false;
    let mut last_caption = std::time::Instant::now();
    let mut segment = intake::Segment::default();
    let mut mic_enabled = capture_enabled;
    let mut screen_gate = ScreenFrameGate::new(
        env::var("ACTL_REALTIME_SCREEN_MIN_INTERVAL_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(900),
    );
    let mut visual_context = RollingVisualContext::<desktop_context::Frame>::new(
        env::var("ACTL_REALTIME_CONTEXT_FRAMES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1),
    );
    let execution_mode = ExecutionMode::from_env();
    let mut post_action_since = None::<std::time::Instant>;
    let mut post_action_frame = None;
    let mut last_shared_frame = None;
    if let Some(display) = display.as_deref_mut()
        && capture_enabled
    {
        display.state.screen_enabled = Some(screen_enabled);
        display.state.mic_enabled = Some(true);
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
                    needs_response = false;
                    post_action_since = None;
                    post_action_frame = None;
                    last_shared_frame = None;
                    display.desktop_frame = None;
                    if let Some(window_session) = &window_session {
                        window_session.invalidate_observation();
                    }
                    notepad.take();
                    discarded = response_active;
                    if let Some(write) = pending_write.as_ref() {
                        write.cancel(display);
                    }
                    if response_active {
                        send_control(socket, "response.cancel")?;
                        display.response_cancel_sent();
                    }
                    display.publish("paused", "操作已暂停", "", "", "");
                }
                "continue" if paused => {
                    paused = false;
                    needs_response = false;
                    display.desktop_frame = None;
                    display.publish("listening", "等待指令", "", "", "");
                }
                "mic_on" | "mic_off" if let Some(media) = media.as_mut() => {
                    let enabled = control.command == "mic_on";
                    media.set_mic(enabled)?;
                    mic_enabled = enabled;
                    audio_ready = false;
                    segment = intake::Segment::default();
                    if !enabled {
                        display.record("audio_coverage", "mic_off", Value::Null,
                        json!({"discarded":media.audio_rx.discard(), "sent":sent_audio.boundary(&media.audio_rx)}),
                        None, AuditMetrics::default());
                        send_control(socket, "input_audio_buffer.clear")?;
                        display.state.live_transcript.clear();
                    }
                    display.state.mic_enabled = Some(enabled);
                    display.heartbeat();
                }
                "screen_on" | "screen_off" if let Some(media) = media.as_mut() => {
                    let next = control.command == "screen_on";
                    if next != screen_enabled {
                        last_shared_frame = None;
                        display.desktop_frame = None;
                        display.desktop_shape = None;
                        if let Some(window_session) = &window_session {
                            window_session.invalidate_observation();
                        }
                        if !next
                            && let Some(write) = pending_write.as_ref().filter(|write| {
                                matches!(write.tool, interaction::INTERACT | vision_decision::TOOL)
                            })
                        {
                            write.cancel(display);
                        }
                        drop(visual_context.drain_for_turn());
                        post_action_since = None;
                        post_action_frame = None;
                        screen_enabled = next;
                        media.set_screen(screen_enabled)?;
                        display.state.screen_enabled = Some(screen_enabled);
                        display.heartbeat();
                    }
                }
                "stop" => {
                    display.publish("stopping", "正在停止", "", "", "");
                    if let Some(write) = pending_write.take() {
                        let _ = write.complete(true, display);
                    }
                    display.state.caption.clear();
                    display.state.live_transcript.clear();
                    display.state.last_transcript.clear();
                    display.state.screen_enabled = None;
                    display.state.mic_enabled = None;
                    display.publish("stopped", "本次已停止", "", "", "用户请求停止");
                    return Ok(handled);
                }
                _ => {}
            }
        }
        if let Some(input) = text_input.as_ref()
            && let Some(display) = display.as_deref_mut()
        {
            if text_deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
                return Err("text session timed out waiting for input or tools to settle".into());
            }
            match input.try_recv() {
                Ok(Ok(text)) if !paused && intake::stop_requested(&text) => {
                    paused = true;
                    needs_response = false;
                    post_action_since = None;
                    post_action_frame = None;
                    discarded |= stop_from_input(
                        socket,
                        display,
                        &window_session,
                        &mut notepad,
                        pending_write.as_ref(),
                        response_active && !discarded,
                    )?;
                    display.record(
                        "text_stop",
                        "received",
                        Value::Null,
                        json!({"bytes":text.len()}),
                        None,
                        AuditMetrics::default(),
                    );
                }
                Ok(Ok(text)) if !paused && !text.trim().is_empty() => {
                    let [event, _] = text_input_events(&text);
                    if let Some(id) = event["event_id"].as_str() {
                        display.text_submitted(id, text.len());
                    }
                    send_event(socket, event)?;
                    wait_for_input = false;
                    needs_response = true;
                }
                Ok(Ok(_)) | Err(mpsc::TryRecvError::Empty) => {}
                Ok(Err(error)) => return Err(error),
                Err(mpsc::TryRecvError::Disconnected) => {
                    text_closed = true;
                }
            }
            if text_closed && pending_write.is_none() && !response_active && !needs_response {
                return Ok(handled);
            }
        }
        if screen_enabled
            && !paused
            && let Some(write) = pending_write.as_ref()
            && write.tool == interaction::INTERACT
            && write.ready()
            && !write.cancelled()
            && post_action_since.is_none()
        {
            post_action_since = Some(std::time::Instant::now());
            if let Some(media) = media.as_ref() {
                media.request_screen_frame();
            }
        }
        if let Some(display) = display.as_deref_mut()
            && ((caption_dirty && last_caption.elapsed().as_millis() >= 100)
                || actl_core::state::unix_ms().saturating_sub(display.state.updated_ms) >= 10_000)
        {
            display.heartbeat();
            caption_dirty = false;
            last_caption = std::time::Instant::now();
        }
        if let Some(media) = media.as_mut() {
            if let Some(display) = display.as_deref_mut() {
                display.audit_media_diagnostics(&media.diagnostic_rx);
                if let Some(dropped) = media.audio_rx.take_drops() {
                    display.note_activity("收音拥堵 · 有片段丢失");
                    caption_dirty = true;
                    display.record(
                        "audio_capture",
                        "dropped",
                        Value::Null,
                        dropped,
                        None,
                        AuditMetrics::default(),
                    );
                }
            }
            while let Ok(result) = media.screen_rx.try_recv() {
                *observed_screen_frames += 1;
                if post_action_frame.is_none()
                    && post_action_since.is_some_and(|since| result.started >= since)
                    && result.exit_code == Some(0)
                    && validate_screen_frame(&result.jpeg).is_ok()
                {
                    post_action_frame = Some(result.into_frame());
                    continue;
                }
                if let Some(frame) = process_screen_capture(
                    result,
                    &mut screen_gate,
                    display.as_deref_mut(),
                    visual_context.latest_mut(),
                ) {
                    *accepted_screen_frames += 1;
                    if let Some(display) = display.as_deref_mut().filter(|d| d.audit.verbose) {
                        let detail = format!(
                            "bytes={};accepted={};queued={}",
                            frame.jpeg.len(),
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
                    visual_context.push(frame);
                }
            }
            for chunk in std::iter::from_fn(|| media.audio_rx.pop()).take(64) {
                let wait_ms = audit::ms(chunk.captured);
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
                        if !paused && !response_active && pending_write.is_none() {
                            display.publish("listening", "可以说话", "", "", "");
                        }
                    }
                }
                send_audio(socket, &chunk.pcm)?;
                sent_audio.mark_sent(&chunk, wait_ms);
                let voiced = audio_has_signal(&chunk.pcm);
                if voiced
                    && !segment.active()
                    && let Some(display) = display.as_deref_mut()
                {
                    if !paused && pending_write.is_none() && !response_active {
                        display.publish("hearing", "正在收音", "", "", "");
                    }
                    display.audit("started", "audio_vad", None, AuditMetrics::default());
                }
                if let Some(reason) = segment.push(voiced) {
                    if let Some(display) = display.as_deref_mut() {
                        display.audit("stopped", "audio_vad", None, AuditMetrics::default());
                    }
                    for frame in visual_context.drain_for_turn() {
                        let bytes = frame.jpeg.len();
                        last_shared_frame = Some(frame.started);
                        send_captured_frame(socket, frame, display.as_deref_mut())?;
                        *submitted_screen_frames += 1;
                        if let Some(display) = display.as_deref_mut() {
                            let detail = format!(
                                "bytes={};submitted={};accepted={}",
                                bytes, submitted_screen_frames, accepted_screen_frames
                            );
                            display.audit(
                                "submitted",
                                "screen_frame",
                                Some(&detail),
                                AuditMetrics::default(),
                            );
                        }
                    }
                    let commit_id = commit_input(socket)?;
                    wait_for_input = false;
                    needs_response |= !paused;
                    if let Some(display) = display.as_deref_mut() {
                        display.commit_audit(
                            commit_id,
                            reason,
                            sent_audio.boundary(&media.audio_rx),
                            true,
                        );
                    }
                }
            }
        }
        if pending_write
            .as_ref()
            .is_some_and(|write| write.ready() && (write.cancelled() || !response_active))
            && let Some(write) = pending_write.take()
            && let Some(display) = display.as_deref_mut()
        {
            let tool = write.tool;
            let cancelled = write.cancelled();
            let links = write.audit_links().clone();
            let (result, output) = write.complete(cancelled, display);
            let review = result["code"] == "NEEDS_REVIEW";
            if cancelled || result["ok"] != true || result["verified"] == true {
                post_action_since = None;
                post_action_frame = None;
            }
            if !cancelled {
                display.note_activity(if review {
                    "等待核对"
                } else if result["verified"] == true {
                    "操作已核验"
                } else if tool == vision_decision::TOOL && result["status"] == "selected" {
                    "已找到候选控件"
                } else if tool == vision_decision::TOOL && result["status"] == "abstained" {
                    "未找到可靠的目标"
                } else if result["ok"] == true
                    && tool != interaction::INTERACT
                    && matches!(
                        tool,
                        "actl_list_windows" | "actl_get" | "actl_snapshot" | "actl_front_report"
                    )
                {
                    "已取得窗口信息"
                } else if result["ok"] == true {
                    "操作已送达 · 等待核验"
                } else {
                    "操作未确认"
                });
                let summary =
                    json!({"ok":result["ok"],"code":result["code"],"verified":result["verified"]});
                display.publish(
                    "working",
                    if review {
                        "等待核对"
                    } else {
                        if tool == vision_decision::TOOL {
                            "已收到视觉判断"
                        } else {
                            "已收到操作结果"
                        }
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
            display.record(
                "tool_result",
                "sent",
                links,
                Value::Null,
                None,
                AuditMetrics::default(),
            );
            if !cancelled && requires_fresh_input(&result) {
                needs_response = false;
                wait_for_input = true;
                let summary =
                    json!({"ok":false,"code":result["code"],"actl_code":result["actl_code"]});
                display.publish(
                    "listening",
                    "等待新指令",
                    tool,
                    &summary.to_string(),
                    "请确认当前窗口后再说",
                );
                continue;
            }
            needs_response |= !cancelled && !paused;
        }
        if pending_write.is_none()
            && let Some(since) = post_action_since
        {
            if paused || !screen_enabled {
                post_action_frame = None;
                post_action_since = None;
            } else if segment.active() {
                if let Some(frame) = post_action_frame.take() {
                    visual_context.push(frame);
                    post_action_since = None;
                    if let Some(display) = display.as_deref_mut() {
                        display.audit(
                            "queued_for_voice",
                            "screen_frame",
                            Some("reason=post_action"),
                            AuditMetrics::default(),
                        );
                    }
                } else if since.elapsed() >= POST_ACTION_FRAME_WAIT {
                    post_action_since = None;
                }
                // Submit the tool result now, then let the current voice turn trigger generation.
                needs_response = false;
            } else if let Some(frame) = post_action_frame.take() {
                if let Some(display) = display.as_deref_mut() {
                    send_audio(socket, &[0; 640])?;
                    last_shared_frame = Some(frame.started);
                    send_captured_frame(socket, frame, Some(display))?;
                    let commit_id = commit_input(socket)?;
                    *submitted_screen_frames += 1;
                    display.commit_audit(
                        commit_id,
                        "post_action_screen",
                        json!({"synthetic_audio_chunks":1,"frame_wait_ms":audit::ms(since)}),
                        false,
                    );
                    display.audit(
                        "submitted",
                        "screen_frame",
                        Some("reason=post_action"),
                        AuditMetrics::default(),
                    );
                }
                post_action_since = None;
            } else if since.elapsed() >= POST_ACTION_FRAME_WAIT {
                if let Some(display) = display.as_deref_mut() {
                    display.record(
                        "screen_frame",
                        "post_action_timeout",
                        Value::Null,
                        json!({"frame_wait_ms":audit::ms(since)}),
                        None,
                        AuditMetrics::default(),
                    );
                }
                post_action_since = None;
            }
        }
        if needs_response
            && !wait_for_input
            && !paused
            && !response_active
            && pending_write.is_none()
            && post_action_since.is_none()
        {
            let event = display
                .as_deref_mut()
                .map_or_else(response_create_event, desktop_context::response_event);
            send_event(socket, event)?;
            needs_response = false;
            response_active = true;
            if let Some(display) = display.as_deref_mut() {
                display.mark_request();
                display.publish("thinking", "正在处理指令", "", "", "");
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
        let kind = event["type"].as_str().unwrap_or_default();
        if let Some(display) = display.as_deref_mut() {
            display.publish_event(&event);
            if paused && kind == "error" && event["error"]["code"] == "response_idle_timeout" {
                display.state.caption.clear();
                display.state.live_transcript.clear();
                display.state.last_transcript.clear();
                display.state.screen_enabled = None;
                display.state.mic_enabled = None;
                display.publish(
                    "stopped",
                    "会话已结束",
                    "",
                    "",
                    "暂停超时，点击麦克风可重新开始",
                );
                return Ok(handled);
            }
            if mic_enabled && kind == "conversation.item.input_audio_transcription.delta" {
                display.state.live_transcript = intake::preview(&event);
                caption_dirty = true;
            }
            if mic_enabled
                && kind == "conversation.item.input_audio_transcription.completed"
                && let Some(transcript) = event["transcript"].as_str()
            {
                display.state.last_transcript = transcript.chars().take(400).collect();
                display.state.live_transcript.clear();
                caption_dirty = true;
                if !paused && intake::stop_requested(transcript) {
                    paused = true;
                    needs_response = false;
                    post_action_since = None;
                    post_action_frame = None;
                    discarded |= stop_from_input(
                        socket,
                        display,
                        &window_session,
                        &mut notepad,
                        pending_write.as_ref(),
                        response_active && !discarded,
                    )?;
                    display.note_activity("收到语音停止指令");
                    display.record(
                        "voice_stop",
                        "received",
                        json!({"item_id":audit::identifier(event["item_id"].as_str())}),
                        Value::Null,
                        None,
                        AuditMetrics::default(),
                    );
                }
            }
        }
        if kind == "response.done" {
            response_active = false;
            if paused || discarded {
                discarded = false;
                continue;
            }
        }
        if kind == "response.created" {
            response_active = true;
        }
        if paused || discarded || wait_for_input {
            if kind == "response.function_call_arguments.done"
                && let Some(display) = display.as_deref_mut()
            {
                display.record(
                    "tool_call",
                    "cancelled",
                    display.response_links(Some(&event)),
                    json!({"reason":if wait_for_input {"waiting_for_fresh_input"} else {"session_paused_or_discarded"}}),
                    None,
                    AuditMetrics::default(),
                );
            }
            continue;
        }
        if let Some(display) = display.as_deref_mut() {
            if kind == "response.created" {
                display.state.caption.clear();
            }
            if matches!(kind, "response.text.delta" | "response.output_text.delta")
                && let Some(delta) = event["delta"].as_str()
            {
                let remaining = 4000_usize.saturating_sub(display.state.caption.len());
                let mut end = remaining.min(delta.len());
                while !delta.is_char_boundary(end) {
                    end -= 1;
                }
                display.state.caption.push_str(&delta[..end]);
                caption_dirty = true;
            }
        }
        if let Some(display) = display.as_deref_mut()
            && event.get("type").and_then(Value::as_str)
                == Some("response.function_call_arguments.done")
        {
            let stage = match event["name"].as_str() {
                Some("actl_list_windows") => "正在查看打开的窗口",
                Some("actl_snapshot" | "actl_front_report") => "正在读取当前窗口",
                Some("actl_get") => "正在读取界面元素",
                Some(notepad::TOOL) => "准备写入记事本",
                Some(window_actions::OPEN) => "正在打开应用",
                Some(window_actions::FOCUS) => "正在切换窗口",
                Some(window_actions::CLOSE) => "正在关闭窗口",
                Some(window_actions::SETTINGS_APPS) => "正在打开设置中的应用页",
                Some(interaction::INSPECT) => "正在读取当前窗口",
                Some(interaction::INTERACT) => "正在操作当前窗口",
                _ => "正在处理工具请求",
            };
            display.note_activity(stage);
            display.publish(
                "working",
                stage,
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
                || window_action.is_some()
                || display.is_some())
        {
            if pending_write.is_some() || post_action_since.is_some() {
                let call_id = event["call_id"]
                    .as_str()
                    .ok_or("function call is missing call_id")?;
                if let Some(display) = display.as_deref_mut() {
                    display.record(
                        "tool_call",
                        "rejected",
                        display.response_links(Some(&event)),
                        json!({"code":"WRITE_PENDING"}),
                        None,
                        AuditMetrics::default(),
                    );
                }
                send_event(
                    socket,
                    function_call_output(call_id, json!({"ok":false,"code":"WRITE_PENDING"})),
                )?;
            } else {
                #[cfg(test)]
                let fixture = fixture_dispatch
                    .as_ref()
                    .and_then(|dispatch| dispatch(&event));
                #[cfg(not(test))]
                let fixture = None;
                let started = if let Some(write) = fixture {
                    Ok(write)
                } else if let Some(tool) = window_action {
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
                                && (tool == vision_decision::TOOL
                                    || last_shared_frame
                                        .is_some_and(|seen| seen.elapsed().as_secs() < 8)),
                        ),
                        None => Err(function_call_output(
                            call_id,
                            notepad::rejected("WINDOW_SESSION_UNAVAILABLE"),
                        )),
                    }
                } else if event["name"] == notepad::TOOL {
                    notepad::start(
                        &event,
                        &mut notepad,
                        display.as_deref().map(RealtimeDisplayPublisher::session_id),
                    )?
                } else {
                    start_read_tool(
                        &event,
                        actl_bin,
                        execution_mode,
                        display.as_deref().map(RealtimeDisplayPublisher::session_id),
                    )
                };
                match started {
                    Ok(mut write) => {
                        if let Some(display) = display.as_deref_mut() {
                            write.attach_audit(display, &event);
                        }
                        *pending_write = Some(write);
                    }
                    Err(output) => {
                        let result = output["item"]["output"]
                            .as_str()
                            .and_then(|text| serde_json::from_str::<Value>(text).ok())
                            .unwrap_or_default();
                        wait_for_input = display.is_some() && requires_fresh_input(&result);
                        if let Some(display) = display.as_deref_mut() {
                            let links = display.response_links(Some(&event));
                            display.record(
                                "tool_call",
                                "rejected",
                                links.clone(),
                                json!({"code":audit::identifier(result["code"].as_str()),
                                   "output_bytes":output["item"]["output"].as_str().map(str::len)}),
                                None,
                                AuditMetrics::default(),
                            );
                            display.continue_after(&links);
                            if wait_for_input {
                                display.publish(
                                    "listening",
                                    "等待新指令",
                                    "",
                                    &result.to_string(),
                                    "请确认当前窗口后再说",
                                );
                            }
                        }
                        send_event(socket, output)?;
                        needs_response = !wait_for_input;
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
                if pending_write.is_none() {
                    display.publish("listening", "等待输入", "", "", "");
                }
            } else {
                break;
            }
        }
    }
    Ok(handled)
}

impl SessionResources {
    fn finish(&mut self, display: &mut RealtimeDisplayPublisher) {
        let Self {
            media,
            sent_audio,
            observed_screen_frames,
            accepted_screen_frames,
            submitted_screen_frames,
            pending_write,
            ..
        } = self;
        if let Some(write) = pending_write.take() {
            let _ = write.complete(true, display);
        }
        if let Some(media) = media {
            let _ = media.set_mic(false);
            let _ = media.set_screen(false);
            display.audit_media_diagnostics(&media.diagnostic_rx);
            if let Some(dropped) = media.audio_rx.take_drops() {
                display.record(
                    "audio_capture",
                    "dropped",
                    Value::Null,
                    dropped,
                    None,
                    AuditMetrics::default(),
                );
            }
            display.record("audio_coverage", "finished", Value::Null,
                json!({"discarded":media.audio_rx.discard(), "uncommitted":sent_audio.boundary(&media.audio_rx)}),
                None, AuditMetrics::default());
            display.record("screen_coverage", "finished", Value::Null, json!({
                "capture_results":observed_screen_frames, "accepted_frames":accepted_screen_frames,
                "submitted_frames":submitted_screen_frames
            }), None, AuditMetrics::default());
        }
    }
}

fn stop_from_input<S: Read + Write>(
    socket: &mut WebSocket<S>,
    display: &mut RealtimeDisplayPublisher,
    window_session: &Option<WindowSession>,
    notepad: &mut Option<NotepadTrial>,
    pending: Option<&notepad::PendingWrite>,
    cancel_response: bool,
) -> Result<bool, String> {
    display.desktop_frame = None;
    if let Some(scope) = window_session {
        scope.invalidate_observation();
    }
    notepad.take();
    if let Some(write) = pending {
        write.cancel(display);
    }
    if cancel_response {
        send_control(socket, "response.cancel")?;
        display.response_cancel_sent();
    }
    display.publish("paused", "操作已暂停", "", "", "");
    Ok(cancel_response)
}

fn requires_fresh_input(result: &Value) -> bool {
    ["code", "actl_code"].into_iter().any(|key| {
        matches!(
            result[key].as_str(),
            Some(
                "PROTOCOL"
                    | "OBSERVATION_FAILED"
                    | "TARGET_CHANGED"
                    | "WINDOW_SESSION_UNAVAILABLE"
                    | "ABORTED"
                    | "RESULT_UNCERTAIN"
                    | "NEEDS_REVIEW"
                    | "APP_NOT_REGISTERED"
                    | "NOT_FOUND"
                    | "VISUAL_DECISION_FAILED"
                    | "VISUAL_CAPTURE_FAILED"
                    | "VISUAL_DECISION_UNAVAILABLE"
                    | "VISUAL_DECISION_ALREADY_USED"
                    | "VISUAL_CANDIDATES_AMBIGUOUS"
                    | "SCROLL_TARGET_AMBIGUOUS"
                    | "SCROLL_TARGET_NOT_REACHED"
                    | "SCROLL_TIME_LIMIT"
                    | "STALE_OBSERVATION"
            )
        )
    })
}

fn send_control<S: Read + Write>(socket: &mut WebSocket<S>, kind: &str) -> Result<(), String> {
    socket
        .send(Message::Text(json!({"type":kind}).to_string().into()))
        .map_err(|error| format!("realtime {kind} send failed: {error}"))
}

pub(super) fn send_event<S: Read + Write>(
    socket: &mut WebSocket<S>,
    event: Value,
) -> Result<(), String> {
    socket
        .send(Message::Text(event.to_string().into()))
        .map_err(|e| format!("realtime function-call response failed: {e}"))
}

#[cfg(test)]
mod text_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Duration;

    #[test]
    fn tool_result_is_sent_before_waiting_for_post_action_screen() {
        for (verified, speaking) in [(false, false), (true, false), (false, true)] {
            let root = env::temp_dir().join(actl_core::new_snapshot_id());
            let paths = actl_core::state::SignalPaths::at(&root);
            let mut display = RealtimeDisplayPublisher::new("fixture");
            display.paths = paths.clone();
            display.base_instructions = "fixture base instructions".into();
            let id = display.session_id().to_owned();
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let (media, screen, audio) = media::test_screen_capture();
            let server = std::thread::spawn(move || {
                let (stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut socket = tungstenite::accept(stream).unwrap();
                if speaking {
                    audio.send([0xe8, 0x03].repeat(320)).unwrap();
                    assert_eq!(
                        read_json(&mut socket).unwrap()["type"],
                        "input_audio_buffer.append"
                    );
                }
                send_event(
                    &mut socket,
                    json!({"type":"response.created","response":{"id":"fixture"}}),
                )
                .unwrap();
                send_event(
                    &mut socket,
                    json!({"type":"response.function_call_arguments.done",
                    "name":interaction::INTERACT,"call_id":"configured-action","arguments":"{}"}),
                )
                .unwrap();
                send_event(&mut socket, json!({"type":"response.done","response":{"id":"fixture","status":"completed"}})).unwrap();
                let output = read_json(&mut socket).unwrap();
                assert_eq!(output["item"]["call_id"], "configured-action");
                let mut image_id = None;
                if !verified {
                    let started = std::time::Instant::now();
                    screen
                        .send(ScreenCaptureResult {
                            started,
                            capture_started_ms: actl_core::state::unix_ms(),
                            jpeg: vec![0xff, 0xd8, 0xff, 0xd9],
                            desktop: desktop_context::observe(&json!({
                                "windows":[{"foreground":true,"hwnd":42,"pid":7,"rect":[0,0,80,60],"title":"private"}],
                                "monitors":[{"rect":[0,0,1920,1080],"primary":true}]
                            }), started),
                            exit_code: Some(0),
                            stderr: String::new(),
                            error: None,
                        })
                        .unwrap();
                    if speaking {
                        socket
                            .get_mut()
                            .set_read_timeout(Some(Duration::from_millis(200)))
                            .unwrap();
                        assert!(
                            read_json(&mut socket).is_err(),
                            "must wait for the ongoing voice turn"
                        );
                        socket
                            .get_mut()
                            .set_read_timeout(Some(Duration::from_secs(3)))
                            .unwrap();
                        for _ in 0..25 {
                            audio.send(vec![0; 640]).unwrap();
                            assert_eq!(
                                read_json(&mut socket).unwrap()["type"],
                                "input_audio_buffer.append"
                            );
                        }
                    } else {
                        assert_eq!(
                            read_json(&mut socket).unwrap()["type"],
                            "input_audio_buffer.append"
                        );
                    }
                    for kind in ["input_image_buffer.append", "input_audio_buffer.commit"] {
                        let event = read_json(&mut socket).unwrap();
                        assert_eq!(event["type"], kind);
                        if kind == "input_image_buffer.append" {
                            image_id = event["event_id"].as_str().map(str::to_owned);
                        }
                    }
                }
                let response = read_json(&mut socket).unwrap();
                assert_eq!(response["type"], "response.create");
                if let Some(image_id) = image_id {
                    let instructions = response["response"]["instructions"].as_str().unwrap();
                    assert!(instructions.starts_with("fixture base instructions"));
                    assert!(!instructions.contains("private"));
                    let context: Value =
                        serde_json::from_str(instructions.rsplit_once('\n').unwrap().1).unwrap();
                    assert_eq!(context["frame_id"], image_id);
                    assert_eq!(context["foreground"]["hwnd"], 42);
                } else {
                    assert!(response.get("response").is_none());
                }
                paths.request_realtime(&id, "stop").unwrap();
                let _ = read_json(&mut socket);
            });
            let (mut socket, _) = tungstenite::connect(format!("ws://{address}")).unwrap();
            set_read_timeout(&mut socket, Duration::from_millis(20)).unwrap();
            let session = SessionResources {
                media: Some(media),
                fixture_dispatch: Some(Box::new(move |event| {
                    Some(notepad::PendingWrite::spawn(
                        event["call_id"].as_str().unwrap(),
                        interaction::INTERACT,
                        None,
                        move |_| json!({"ok":true,"verified":verified}),
                    ))
                })),
                ..SessionResources::default()
            };
            assert_eq!(
                serve(&mut socket, None, Some(&mut display), session, None, None).unwrap(),
                1
            );
            drop(socket);
            server.join().unwrap();
            drop(display);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn continuous_speech_is_committed_and_voice_pause_keeps_the_mic() {
        let root = env::temp_dir().join(event_id("actl-continuous-voice-tests"));
        let paths = actl_core::state::SignalPaths::at(&root);
        let mut display = RealtimeDisplayPublisher::new("fixture");
        display.paths = paths.clone();
        display.audit.verbose = false;
        let id = display.session_id().to_owned();
        fs::create_dir_all(&root).unwrap();
        let script = root.join("fixture-actl.cmd");
        fs::write(&script, concat!(r#"@echo {"ok":true,"command":"list-windows","duration_ms":7,"data":{"windows":[{"title":"private-fixture-window","hwnd":42,"pid":12,"visible":true}]}}"#, "\r\n")).unwrap();
        let (media, audio) = media::test_capture();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(4)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let voiced = [0xe8, 0x03].repeat(320);
            for _ in 0..125 {
                audio.send(voiced.clone()).unwrap();
            }
            for _ in 0..125 {
                assert_eq!(
                    read_json(&mut socket).unwrap()["type"],
                    "input_audio_buffer.append"
                );
            }
            assert_eq!(
                read_json(&mut socket).unwrap()["type"],
                "input_audio_buffer.commit"
            );
            assert_eq!(read_json(&mut socket).unwrap()["type"], "response.create");
            for event in [
                json!({"type":"input_audio_buffer.committed","item_id":"audio_test"}),
                json!({"type":"conversation.item.input_audio_transcription.delta","item_id":"audio_test","text":"private-asr-delta"}),
                json!({"type":"conversation.item.input_audio_transcription.completed","item_id":"audio_test","transcript":"顺便把窗口移到右屏。"}),
                json!({"type":"response.created","response":{"id":"resp_test"}}),
                json!({"type":"response.text.delta","response_id":"resp_test","delta":"private-model-delta"}),
                json!({"type":"response.text.delta","response_id":"resp_test","delta":"private-model-delta"}),
                json!({"type":"response.function_call_arguments.done","response_id":"resp_test","call_id":"call_test","name":"actl_list_windows","arguments":"{}"}),
                json!({"type":"response.done","response":{"id":"resp_test","status":"completed","usage":{
                    "input_tokens":12,"output_tokens":5,"total_tokens":17,
                    "input_tokens_details":{"audio_tokens":10,"text_tokens":2},
                    "output_tokens_details":{"text_tokens":5}
                }}}),
            ] {
                send_event(&mut socket, event).unwrap();
            }
            let result = read_json(&mut socket).unwrap();
            assert_eq!(result["item"]["call_id"], "call_test");
            assert!(
                result["item"]["output"]
                    .as_str()
                    .unwrap()
                    .contains("private-fixture-window")
            );
            assert_eq!(read_json(&mut socket).unwrap()["type"], "response.create");
            audio.send(voiced.clone()).unwrap();
            assert_eq!(
                read_json(&mut socket).unwrap()["type"],
                "input_audio_buffer.append"
            );
            send_event(
                &mut socket,
                json!({"type":"conversation.item.input_audio_transcription.completed",
                "transcript":"停，先别移。"}),
            )
            .unwrap();
            assert_eq!(read_json(&mut socket).unwrap()["type"], "response.cancel");
            audio.send(voiced).unwrap();
            assert_eq!(
                read_json(&mut socket).unwrap()["type"],
                "input_audio_buffer.append"
            );
            let state = paths.read_realtime().unwrap();
            assert_eq!(state.status, "paused");
            assert_eq!(state.mic_enabled, Some(true));
            assert_eq!(state.last_transcript, "停，先别移。");
            paths.request_realtime(&id, "stop").unwrap();
            let _ = read_json(&mut socket);
        });
        let (mut socket, _) = tungstenite::connect(format!("ws://{address}")).unwrap();
        set_read_timeout(&mut socket, Duration::from_millis(30)).unwrap();
        assert_eq!(
            serve_function_calls_with_display_and_media(
                &mut socket,
                script.to_str(),
                Some(&mut display),
                Some(media)
            )
            .unwrap(),
            1
        );
        drop(socket);
        server.join().unwrap();
        display.finish("completed", "fixture");
        let audit = fs::read_to_string(display.paths.realtime_audit_file()).unwrap();
        for content in [
            "private-asr-delta",
            "private-model-delta",
            "private-fixture-window",
            "顺便把窗口移到右屏。",
        ] {
            assert!(!audit.contains(content), "{content}");
        }
        let events: Vec<Value> = audit
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let record = |kind, status| {
            events
                .iter()
                .find(|v| v["kind"] == kind && v["status"] == status)
                .unwrap()
        };
        let segment = record("audio_buffer", "committed");
        assert_eq!(segment["detail"], "max_duration");
        assert_eq!(segment["data"]["sent_chunks"], 125);
        assert_eq!(segment["data"]["capture"]["captured_chunks"], 125);
        let transcript = record("transcription", "first");
        assert_eq!(
            transcript["links"]["segment_id"],
            segment["links"]["segment_id"]
        );
        assert_eq!(transcript["links"]["item_id"], "audio_test");
        assert!(transcript["data"]["commit_to_event_ms"].is_u64());
        let queued = record("tool_call", "queued");
        let result = record("tool_result", "observed");
        assert_eq!(queued["links"], result["links"]);
        assert_eq!(
            queued["links"]["segment_ids"][0],
            segment["links"]["segment_id"]
        );
        assert_eq!(queued["links"]["response_id"], "resp_test");
        assert_eq!(queued["links"]["tool_call_id"], "call_test");
        assert!(queued["data"]["commit_to_tool_call_ms"].is_u64());
        assert!(result["data"]["output_bytes"].as_u64().unwrap() > 0);
        assert_eq!(result["data"]["output_item_counts"]["windows"], 1);
        assert_eq!(result["data"]["native_calls"][0]["native_duration_ms"], 7);
        let usage = record("response_usage", "ok");
        assert_eq!(usage["links"]["response_id"], "resp_test");
        assert_eq!(usage["data"]["input_tokens_details"]["audio_tokens"], 10);
        assert_eq!(usage["total_tokens"], 17);
        let response = record("response", "done");
        assert_eq!(response["data"]["event_counts"]["response.text.delta"], 2);
        assert_eq!(
            events
                .iter()
                .filter(|v| v["kind"] == "first_response")
                .count(),
            1
        );
        assert!(
            events
                .iter()
                .any(|v| v["links"]["continuation_of"]["tool_call_id"] == "call_test")
        );
        assert!(
            events
                .windows(2)
                .all(|pair| pair[0]["seq"].as_u64() < pair[1]["seq"].as_u64()
                    && pair[0]["elapsed_ms"].as_u64() <= pair[1]["elapsed_ms"].as_u64())
        );
        drop(display);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn protocol_failure_waits_for_fresh_input_instead_of_requesting_continuation() {
        let root = env::temp_dir().join(event_id("actl-protocol-stop"));
        let paths = actl_core::state::SignalPaths::at(&root);
        let mut display = RealtimeDisplayPublisher::new("fixture");
        display.paths = paths.clone();
        let id = display.session_id().to_owned();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(250)))
                .unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            send_event(
                &mut socket,
                json!({"type":"response.function_call_arguments.done",
                "call_id":"missing-anchor","name":"actl_front_report","arguments":"{}"}),
            )
            .unwrap();
            let output = read_json(&mut socket).unwrap();
            let result: Value =
                serde_json::from_str(output["item"]["output"].as_str().unwrap()).unwrap();
            assert_eq!(result["code"], "PROTOCOL");
            assert!(read_json(&mut socket).is_err());
            assert_eq!(paths.read_realtime().unwrap().stage, "等待新指令");
            paths.request_realtime(&id, "stop").unwrap();
            let _ = read_json(&mut socket);
        });
        let (mut socket, _) = tungstenite::connect(format!("ws://{address}")).unwrap();
        set_read_timeout(&mut socket, Duration::from_millis(30)).unwrap();
        assert_eq!(
            serve_function_calls_with_display(&mut socket, None, Some(&mut display)).unwrap(),
            1
        );
        drop(socket);
        server.join().unwrap();
        drop(display);
        fs::remove_dir_all(root).unwrap();
    }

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
            socket.send(Message::Text(json!({"type":"response.function_call_arguments.done", "call_id":"must-not-dispatch", "name":"actl_list_windows", "arguments":"{}"}).to_string().into())).unwrap();
            socket
                .send(Message::Text(
                    json!({"type":"response.text.delta", "delta":"discard this"})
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
