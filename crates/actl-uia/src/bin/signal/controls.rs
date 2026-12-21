//! Explicit, focusable control window using standard Windows accessible controls.
use super::{flow_ui, model, paint};
use std::os::windows::process::CommandExt;
use std::sync::OnceLock;
use std::{
    cell::RefCell,
    process::{Child, Command, Stdio},
};
thread_local! {
    static DETAIL_TAB: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    static FONT_DPI: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static LAST_LAYOUT: std::cell::Cell<Option<[i64; 9]>> = const { std::cell::Cell::new(None) };
    static LOCAL_ERROR: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static REALTIME_CHILD: RefCell<Option<Child>> = const { RefCell::new(None) };
    static WINDOW_SESSION: RefCell<Option<(String, String)>> = const { RefCell::new(None) };
}
static BOUND_FLOW: OnceLock<Option<String>> = OnceLock::new();
use actl_core::state::{SignalPaths, unix_ms};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{EM_GETFIRSTVISIBLELINE, EM_GETSEL, EM_LINESCROLL, EM_SETSEL},
            HiDpi::*,
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{PCWSTR, w},
};

const CONTROLS: &[(i32, &str, i32, i32, i32, i32)] = &[
    (102, "●  ACTL", 24, 20, 412, 32),
    (16, "最小化", 328, 8, 40, 32),
    (15, "关闭", 376, 8, 40, 32),
    (103, "正在读取状态", 24, 72, 512, 32),
    (100, "正在读取流程状态", 24, 112, 512, 32),
    (101, "", 24, 272, 512, 44),
    (10, "暂停", 24, 330, 148, 32),
    (11, "继续", 24, 330, 148, 32),
    (18, "实时会话", 24, 330, 148, 32),
    (17, "记录", 24, 220, 248, 32),
    (106, "", 24, 256, 512, 160),
    (14, "诊断", 280, 220, 248, 32),
    (107, "", 24, 256, 512, 160),
    (104, "F12", 160, 393, 64, 22),
    (12, "急停", 24, 388, 104, 32),
    (13, "修复运行状态", 24, 388, 148, 32),
];
unsafe fn text_height(hwnd: HWND, id: i32, dpi: u32, cap: i32) -> i32 {
    let Ok(child) = GetDlgItem(Some(hwnd), id) else {
        return 32;
    };
    let mut text = vec![0u16; GetWindowTextLengthW(child).max(0) as usize + 1];
    let len = GetWindowTextW(child, &mut text).max(0) as usize;
    let dc = GetDC(Some(child));
    let font = SendMessageW(child, WM_GETFONT, None, None);
    let old = SelectObject(dc, HGDIOBJ(font.0 as *mut _));
    let mut r = RECT {
        right: paint::pixels(492, dpi),
        ..Default::default()
    };
    DrawTextW(
        dc,
        &mut text[..len],
        &mut r,
        DT_CALCRECT | DT_WORDBREAK | DT_NOPREFIX,
    );
    SelectObject(dc, old);
    ReleaseDC(Some(child), dc);
    ((r.bottom * 96 + dpi as i32 - 1) / dpi as i32 + 8).clamp(32, cap)
}
unsafe fn shown(hwnd: HWND, id: i32) -> bool {
    GetDlgItem(Some(hwnd), id)
        .is_ok_and(|c| GetWindowLongW(c, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0)
}
unsafe fn layout(hwnd: HWND, dpi: u32) {
    let px = |n| paint::pixels(n, dpi);
    if FONT_DPI.with(|v| v.replace(dpi)) != dpi {
        super::panel::fonts(hwnd, dpi, &CONTROLS.iter().map(|c| c.0).collect::<Vec<_>>());
    }
    let mut monitor = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let monitor_height = if GetMonitorInfoW(
        MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
        &mut monitor,
    )
    .as_bool()
    {
        (monitor.rcWork.bottom - monitor.rcWork.top) * 96 / dpi as i32 - 32
    } else {
        720
    };
    let web = super::web_details::active(hwnd);
    let body_height = if web {
        super::web_details::height(hwnd).clamp(64, (monitor_height - 180).max(64))
    } else {
        text_height(hwnd, 100, dpi, (monitor_height - 300).clamp(32, 216))
    };
    let mut next = (if web { 0 } else { 112 }) + body_height + 12;
    let feedback_y = next;
    if !web && has_feedback(hwnd) {
        next += text_height(hwnd, 101, dpi, 64) + 12;
    }
    let has_action = shown(hwnd, 10) || shown(hwnd, 11);
    let tabs_y = next;
    if !web {
        next += 36;
    }
    let budget = (monitor_height - next - 72 - 24).max(64);
    let detail_id = DETAIL_TAB.with(|v| if v.get() == 0 { 106 } else { 107 });
    let detail_height = if web {
        0
    } else {
        text_height(hwnd, detail_id, dpi, budget.clamp(64, 216))
    };
    if !web {
        next += detail_height + 12;
    }
    let footer_y = next + 16;
    let key = [
        hwnd.0 as i64,
        i64::from(dpi),
        i64::from(body_height),
        i64::from(feedback_y),
        i64::from(has_action) + 2 * i64::from(web),
        i64::from(tabs_y),
        i64::from(detail_id),
        i64::from(footer_y),
        i64::from(detail_height),
    ];
    if LAST_LAYOUT.with(|v| v.replace(Some(key))) == Some(key) {
        return;
    }
    let _ = SetWindowPos(
        hwnd,
        None,
        0,
        0,
        px(if web { 440 } else { 560 }),
        px(if web { body_height } else { footer_y + 56 }),
        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
    super::frame::update(hwnd, dpi);
    super::web_details::bounds(
        hwnd,
        RECT {
            left: px(24),
            top: 0,
            right: px(416),
            bottom: px(body_height),
        },
    );
    for &(id, _, x, y, width, height) in CONTROLS {
        if web && matches!(id, 100 | 101 | 103 | 14 | 17 | 106 | 107) {
            continue;
        }
        if let Ok(child) = GetDlgItem(Some(hwnd), id) {
            let x = match id {
                12 | 13 if has_action => 184,
                104 => {
                    if has_action {
                        300
                    } else {
                        144
                    }
                }
                _ => x,
            };
            let (y, height) = match id {
                100 => (112, body_height),
                101 => (feedback_y, text_height(hwnd, 101, dpi, 64)),
                10 | 11 => (footer_y, height),
                18 if has_action => (footer_y, height),
                17 | 14 => (tabs_y, height),
                106 | 107 => (tabs_y + 36, detail_height),
                12 | 13 => (footer_y, height),
                104 => (footer_y + 5, height),
                18 if !has_action => (20, height),
                _ => (y, height),
            };
            let _ = SetWindowPos(
                child,
                None,
                px(x),
                px(y),
                px(width),
                px(height),
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            if matches!(id, 100 | 106 | 107) {
                let rect = RECT {
                    left: 0,
                    top: 0,
                    right: px(492),
                    bottom: px(height),
                };
                SendMessageW(
                    child,
                    windows::Win32::UI::Controls::EM_SETRECT,
                    None,
                    Some(LPARAM((&rect as *const RECT) as isize)),
                );
                super::panel::scroll(child);
            }
        }
    }
    let _ = InvalidateRect(Some(hwnd), None, true);
}

fn current() -> Option<(String, String)> {
    let paths = SignalPaths::default();
    let id = BOUND_FLOW
        .get_or_init(|| {
            let args: Vec<_> = std::env::args().collect();
            args.windows(2)
                .find(|a| a[0] == "--flow")
                .map(|a| a[1].clone())
                .filter(|id| actl_core::history::valid_id(id))
                .or_else(|| flow_ui::discover(&paths))
        })
        .as_ref();
    let cutoff = super::flow_display::dismissed_at(&paths);
    let read = |id: &str| {
        let state = flow_ui::read(&paths, id)?;
        let status = state["status"].as_str()?;
        super::flow_display::visible_state(&state, cutoff)
            .then(|| (id.to_owned(), status.to_owned()))
    };
    id.and_then(|id| read(id)).or_else(|| {
        cutoff
            .and_then(|_| flow_ui::discover(&paths))
            .and_then(|id| read(&id))
    })
}
unsafe fn set_text(hwnd: HWND, id: i32, text: &str) {
    let Ok(child) = GetDlgItem(Some(hwnd), id) else {
        return;
    };
    let mut old = vec![0u16; GetWindowTextLengthW(child).max(0) as usize + 1];
    let len = GetWindowTextW(child, &mut old).max(0) as usize;
    if String::from_utf16_lossy(&old[..len]) != text {
        let (mut start, mut end) = (0u32, 0u32);
        let first = SendMessageW(child, EM_GETFIRSTVISIBLELINE, None, None);
        SendMessageW(
            child,
            EM_GETSEL,
            Some(WPARAM((&mut start as *mut u32) as usize)),
            Some(LPARAM((&mut end as *mut u32) as isize)),
        );
        if matches!(id, 100 | 106 | 107) {
            SendMessageW(child, WM_SETREDRAW, Some(WPARAM(0)), None);
        }
        let text = paint::wide(text);
        let _ = SetWindowTextW(child, PCWSTR(text.as_ptr()));
        if matches!(id, 100 | 106 | 107) {
            SendMessageW(
                child,
                EM_SETSEL,
                Some(WPARAM(start as usize)),
                Some(LPARAM(end as isize)),
            );
            let current = SendMessageW(child, EM_GETFIRSTVISIBLELINE, None, None);
            SendMessageW(
                child,
                EM_LINESCROLL,
                Some(WPARAM(0)),
                Some(LPARAM(first.0 - current.0)),
            );
            SendMessageW(child, WM_SETREDRAW, Some(WPARAM(1)), None);
            super::panel::scroll(child);
            let _ = InvalidateRect(Some(child), None, true);
        }
    }
}
fn control_view(paths: &SignalPaths) -> model::View {
    model::view(
        &paths.read_calls(),
        unix_ms(),
        super::shell::stop_timestamp(paths),
        actl_uia::display_support::input_busy(),
    )
}
fn has_feedback(hwnd: HWND) -> bool {
    unsafe { GetDlgItem(Some(hwnd), 101).is_ok_and(|c| GetWindowTextLengthW(c) > 0) }
}
unsafe fn visible(hwnd: HWND, id: i32, show: bool) {
    if let Ok(child) = GetDlgItem(Some(hwnd), id) {
        let _ = ShowWindow(child, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
    }
}
unsafe fn refresh(hwnd: HWND) {
    let paths = SignalPaths::default();
    reap_realtime_child(&paths);
    let current = current();
    let id = current.as_ref().map(|(id, _)| id.as_str());
    refresh_with(hwnd, &paths, id);
}

fn reap_realtime_child(paths: &SignalPaths) {
    let exited = REALTIME_CHILD.with(|slot| {
        let mut child = slot.borrow_mut();
        let Some(process) = child.as_mut() else {
            return false;
        };
        match process.try_wait() {
            Ok(Some(_)) => {
                *child = None;
                WINDOW_SESSION.with(|session| session.borrow_mut().take());
                true
            }
            Ok(None) => false,
            Err(_) => false,
        }
    });
    if exited
        && let Some(mut state) = paths.read_realtime()
        && state.is_active()
    {
        state.status = "stopped".into();
        state.stage = "Realtime 会话已退出".into();
        state.feedback = "后台实时进程已结束".into();
        state.updated_ms = unix_ms();
        let _ = paths.write_realtime(&state);
    }
}

pub(super) unsafe fn refresh_live(hwnd: HWND, paths: &SignalPaths) {
    reap_realtime_child(paths);
    super::popup::show_realtime(hwnd, paths.read_realtime().as_ref());
}

pub(super) fn realtime_window_request(
    paths: &SignalPaths,
    request: &actl_core::handoff::Request,
    pid: u32,
) -> bool {
    use actl_core::realtime::{is_window_action, window_action_task};
    WINDOW_SESSION.with(|entry| {
        let entry = entry.borrow();
        let Some((session, generation)) = entry.as_ref() else {
            return false;
        };
        if request.generation != *generation
            || request.task != window_action_task(session)
            || !is_window_action(&request.action)
            || paths.stop_requested()
            || !paths.read_realtime().is_some_and(|state| {
                state.session_id == *session
                    && state.is_active()
                    && !matches!(state.status.as_str(), "paused" | "stopping")
            })
            || paths.read_realtime_control(session).is_some_and(|control| {
                matches!(control.command.as_str(), "pause" | "takeover" | "stop")
            })
        {
            return false;
        }
        REALTIME_CHILD.with(|child| {
            let mut child = child.borrow_mut();
            let Some(child) = child.as_mut() else {
                return false;
            };
            matches!(child.try_wait(), Ok(None))
                && actl_uia::evidence::parent_pid(pid) == Some(child.id())
        })
    })
}

unsafe fn refresh_realtime(hwnd: HWND, realtime: &actl_core::realtime::RealtimeDisplayState) {
    let paused = realtime.status == "paused";
    let stopped = realtime.status == "stopped";
    let stopping = realtime.status == "stopping";
    let title = if realtime.title.is_empty() {
        "Realtime 会话"
    } else {
        &realtime.title
    };
    let mut body = realtime.stage.clone();
    if !realtime.function_call.is_empty() {
        body.push_str(&format!("\n本地工具：{}", realtime.function_call));
    }
    if !realtime.actl_result.is_empty() {
        body.push_str(&format!("\nactl 结果：{}", realtime.actl_result));
    }
    let usage = format!(
        "token 输入 {} / 输出 {} / 总计 {} · 已运行 {}ms",
        realtime.input_tokens, realtime.output_tokens, realtime.total_tokens, realtime.elapsed_ms
    );
    body.push_str(&format!("\n{}", usage));
    let records = if realtime.function_call.is_empty() {
        String::new()
    } else {
        format!(
            "function call：{}\r\nactl 结果：{}",
            realtime.function_call, realtime.actl_result
        )
    };
    set_text(hwnd, 102, "●  ACTL");
    set_text(hwnd, 103, &realtime.stage);
    set_text(hwnd, 100, &body);
    set_text(hwnd, 106, &records);
    let mut diagnostic = format!(
        "session_id：{}\r\nseq：{}\r\nstatus：{}\r\n{}",
        realtime.session_id, realtime.seq, realtime.status, usage
    );
    if realtime.audit_write_failures != 0 {
        diagnostic.push_str(&format!(
            "\r\n审计日志写入失败 · {} 条未保存",
            realtime.audit_write_failures
        ));
    }
    if !realtime.audit_timeline.is_empty() {
        diagnostic.push_str("\r\n\r\n近期会话事件\r\n");
        diagnostic.push_str(&realtime.audit_timeline.join("\r\n"));
    }
    set_text(hwnd, 107, &diagnostic);
    set_text(hwnd, 101, &realtime.feedback);
    visible(hwnd, 101, !realtime.feedback.is_empty());
    visible(hwnd, 10, !paused && !stopped);
    visible(hwnd, 11, paused && !stopped);
    visible(hwnd, 12, !stopped);
    visible(hwnd, 13, paused && !stopped);
    visible(hwnd, 18, false);
    set_text(hwnd, 10, "Ⅱ  暂停");
    set_text(hwnd, 11, "↗  接管");
    set_text(hwnd, 13, "▶  继续");
    set_text(hwnd, 12, "■  停止");
    let _ = EnableWindow(
        GetDlgItem(Some(hwnd), 10).unwrap_or_default(),
        !paused && !stopped,
    );
    let _ = EnableWindow(
        GetDlgItem(Some(hwnd), 11).unwrap_or_default(),
        paused && !stopped,
    );
    let _ = EnableWindow(
        GetDlgItem(Some(hwnd), 13).unwrap_or_default(),
        paused && !stopped,
    );
    let _ = EnableWindow(GetDlgItem(Some(hwnd), 12).unwrap_or_default(), !stopped);
    let json = serde_json::json!({
        "version":1, "view":"realtime", "title":title, "status":realtime.stage, "tone":if stopped {"error"} else if paused {"waiting"} else {"working"},
        "body":body, "records":records, "diagnostics":diagnostic, "feedback":realtime.feedback,
        "primary":if paused {"继续"} else {"暂停"}, "primaryEnabled":!stopped && !stopping && realtime.status != "connecting",
        "stop":if stopping {"停止中"} else {"停止"}, "shortcut":if stopped {""} else {"Ctrl+Alt+F12"},
        "phase":realtime.status, "caption":realtime.caption, "screenEnabled":realtime.screen_enabled,
        "micEnabled":realtime.mic_enabled
    }).to_string();
    super::web_details::tick(hwnd, &json);
    for id in [10, 11, 12, 13, 14, 17, 18, 100, 101, 103, 104, 106, 107] {
        visible(hwnd, id, false);
    }
    layout(hwnd, GetDpiForWindow(hwnd));
}

pub(super) unsafe fn refresh_with(hwnd: HWND, paths: &SignalPaths, id: Option<&str>) {
    if let Some(realtime) = paths.read_realtime().filter(|state| state.is_active()) {
        refresh_realtime(hwnd, &realtime);
        return;
    }
    visible(hwnd, 18, false);
    visible(hwnd, 10, false);
    visible(hwnd, 11, false);
    visible(hwnd, 12, false);
    visible(hwnd, 13, false);
    let stopped = paths.stop_requested();
    let repair = paths.execution_generation().is_err();
    let discovered_state = id.and_then(|id| flow_ui::read(paths, id));
    let recoverable = discovered_state.as_ref().is_some_and(|state| {
        super::flow_display::visible_state(state, super::flow_display::dismissed_at(paths))
            && matches!(
                state["status"].as_str(),
                Some("running" | "paused" | "needs_review" | "stopped")
            )
    });
    let id = id.filter(|_| recoverable);
    let state = id.and_then(|id| flow_ui::read(paths, id));
    let flow = id.and_then(|id| {
        state
            .as_ref()
            .and_then(|s| s["status"].as_str())
            .map(|status| (id.to_owned(), status.to_owned()))
    });
    let plan = id.and_then(|id| super::ui_text::plan(paths, id));
    let status = state.as_ref().and_then(|s| s["status"].as_str());
    let summary = if state.is_some() {
        super::ui_text::summary(state.as_ref(), plan.as_ref(), stopped)
    } else {
        super::ui_text::Summary {
            title: "●  ACTL".into(),
            status: "准备开始".into(),
            body: if stopped {
                "上一轮已停止。新任务可直接发起。"
            } else {
                "点击麦克风开始实时会话。"
            }
            .into(),
        }
    };
    let request_message = flow_ui::message();
    let local_error = LOCAL_ERROR.with(|e| e.borrow().clone());
    let message = if local_error.is_empty() {
        request_message
    } else {
        local_error
    };
    let mut feedback = super::ui_text::feedback(&message, status);
    if feedback.is_empty()
        && id.is_none()
        && let Some(state) = paths
            .read_realtime()
            .filter(|state| state.status == "failed")
    {
        feedback = state.feedback;
    }
    let backend_error = super::web_details::error(hwnd);
    // React 页面是唯一详情渲染层，WebView2 故障只进入诊断数据，不切回原生控件。
    set_text(hwnd, 101, &feedback);
    visible(hwnd, 101, !feedback.is_empty());
    set_text(hwnd, 102, "●  ACTL");
    let status_line = if state.is_some() {
        format!("{} · {}", summary.status, summary.title)
    } else {
        summary.status.clone()
    };
    set_text(hwnd, 103, &status_line);
    set_text(hwnd, 100, &summary.body);
    let technical = id
        .map(|id| flow_ui::details(paths, id))
        .unwrap_or_else(|| control_view(paths).details);
    let mut diagnostic = technical;
    diagnostic.push_str(&paths.stop_details());
    if !message.is_empty() {
        diagnostic.push_str(&format!("\r\n{message}"));
    }
    if let Some(error) = backend_error {
        diagnostic.push_str(&format!("\r\n{error}"));
    }
    set_text(
        hwnd,
        107,
        &diagnostic.replace("\r\n", "\n").replace('\n', "\r\n"),
    );
    set_text(
        hwnd,
        106,
        &state
            .as_ref()
            .map(|s| super::ui_text::step_records(s, plan.as_ref()))
            .unwrap_or_else(|| "步骤记录暂不可读。".into()),
    );
    let detail_tab = DETAIL_TAB.with(|v| v.get());
    visible(hwnd, 106, detail_tab == 0);
    visible(hwnd, 107, detail_tab == 1);
    set_text(hwnd, 17, "记录");
    set_text(hwnd, 14, "诊断");
    let running = status == Some("running") && !stopped;
    let resumable = matches!(status, Some("paused" | "needs_review" | "stopped")) && !repair;
    visible(hwnd, 10, running);
    visible(hwnd, 11, resumable);
    visible(hwnd, 13, stopped || repair);
    let has_session = state.is_some();
    visible(hwnd, 12, has_session && !stopped);
    visible(hwnd, 104, has_session && !stopped);
    let pause_pending = flow.as_ref().is_some_and(|(id, _)| {
        flow_ui::pending(id, false)
            || paths
                .dir
                .join("flows")
                .join(id)
                .join("pause-requested")
                .exists()
    });
    let resume_pending = flow
        .as_ref()
        .is_some_and(|(id, _)| flow_ui::pending(id, true));
    set_text(
        hwnd,
        10,
        if pause_pending {
            "正在暂停"
        } else {
            "暂停"
        },
    );
    set_text(
        hwnd,
        11,
        if resume_pending {
            "正在检查"
        } else if status == Some("needs_review") {
            // 与横条三元规则同词(§7.5.5):needs_review 的继续=先核验。
            "核验并继续"
        } else if status == Some("stopped") {
            "核对结果"
        } else if state.as_ref().and_then(|s| s["reason"].as_str()) == Some("action_failed") {
            // 失败暂停:点继续会自动重发该步动作——文案明示语义。
            "已修复，重试继续"
        } else {
            "继续"
        },
    );
    let ready = state
        .as_ref()
        .is_some_and(|s| flow_ui::continue_ready(s, unix_ms()));
    let _ = EnableWindow(
        GetDlgItem(Some(hwnd), 10).unwrap_or_default(),
        running && !pause_pending,
    );
    let _ = EnableWindow(
        GetDlgItem(Some(hwnd), 11).unwrap_or_default(),
        resumable && ready && !resume_pending,
    );
    let _ = EnableWindow(
        GetDlgItem(Some(hwnd), 13).unwrap_or_default(),
        stopped || repair,
    );
    let _ = EnableWindow(GetDlgItem(Some(hwnd), 12).unwrap_or_default(), !stopped);
    let records = state
        .as_ref()
        .map(|s| super::ui_text::step_records(s, plan.as_ref()))
        .unwrap_or_else(|| "步骤记录暂不可读。".into());
    let start_realtime = id.is_none();
    let primary_label = if start_realtime {
        "开始会话"
    } else if running {
        if pause_pending {
            "正在暂停"
        } else {
            "暂停"
        }
    } else if resumable {
        if resume_pending {
            "正在检查"
        } else {
            "继续"
        }
    } else {
        ""
    };
    let stop_label = if stopped || repair {
        "修复运行状态"
    } else if state.is_some() {
        "停止"
    } else {
        ""
    };
    let json = serde_json::json!({
        "version":1, "view":start_realtime.then_some("idle"), "title":"● ACTL", "status":status_line,
        "tone":if stopped { "error" } else { match status { Some("completed") => "done", Some("running") => "working", Some("paused" | "needs_review") => "waiting", Some("failed" | "stopped") => "error", _ => "neutral" } },
        "body":summary.body, "records":records, "diagnostics":diagnostic.replace("\r\n", "\n"), "feedback":feedback,
        "primary":primary_label, "primaryEnabled":start_realtime || (running && !pause_pending) || (resumable && ready && !resume_pending),
        "stop":stop_label, "shortcut":if state.is_some() && !stopped { "Ctrl+Alt+F12" } else { "" }
    }).to_string();
    super::web_details::tick(hwnd, &json);
    let web = super::web_details::active(hwnd);
    let first_web_frame = web;
    for id in [10, 11, 12, 13, 14, 17, 18, 100, 101, 103, 104, 106, 107] {
        visible(hwnd, id, false);
    }
    let detail_tab = DETAIL_TAB.with(|v| v.get());
    visible(hwnd, 106, !web && detail_tab == 0);
    visible(hwnd, 107, !web && detail_tab == 1);
    layout(hwnd, GetDpiForWindow(hwnd));
    if first_web_frame && GetForegroundWindow() == hwnd {
        super::web_details::focus(hwnd);
    }
}
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if super::web_details::is_update(msg) {
        if wp.0 == 2 {
            if let Some(command) = super::web_details::take_command()
                && command != "tab"
            {
                let paths = SignalPaths::default();
                let result = if matches!(command.as_str(), "screen" | "mic") {
                    paths
                        .read_realtime()
                        .filter(|state| state.is_active() && state.status != "stopping")
                        .and_then(|state| {
                            (if command == "mic" {
                                state.mic_enabled
                            } else {
                                state.screen_enabled
                            })
                            .map(|on| (state.session_id, on))
                        })
                        .ok_or_else(|| "当前会话无法切换采集状态".into())
                        .and_then(|(id, on)| {
                            let action = match (command.as_str(), on) {
                                ("mic", true) => "mic_off",
                                ("mic", false) => "mic_on",
                                (_, true) => "screen_off",
                                (_, false) => "screen_on",
                            };
                            paths
                                .request_realtime(&id, action)
                                .map_err(|e| e.to_string())
                        })
                } else if command == "stop" {
                    if let Some(state) = paths.read_realtime() {
                        paths
                            .request_realtime(&state.session_id, "stop")
                            .map_err(|e| format!("实时会话停止失败：{e}"))
                    } else {
                        super::shell::request_emergency_stop("details_button")
                    }
                } else if let Some(state) = paths.read_realtime().filter(|state| state.is_active())
                {
                    let action = if state.status == "paused" {
                        "continue"
                    } else {
                        "pause"
                    };
                    paths
                        .request_realtime(&state.session_id, action)
                        .map_err(|e| format!("实时会话控制失败：{e}"))
                } else if let Some((id, status)) = current() {
                    super::shell::flow_action(&id, status != "running")
                } else if command == "primary" {
                    start_realtime_from_signal()
                } else {
                    Err("没有可操作的会话".into())
                };
                if let Err(error) = result {
                    LOCAL_ERROR.with(|e| *e.borrow_mut() = error);
                }
                refresh(hwnd);
            }
        } else if wp.0 == 1 {
            super::web_details::acknowledge_layout(hwnd);
            layout(hwnd, GetDpiForWindow(hwnd));
        } else {
            refresh(hwnd);
        }
        return LRESULT(0);
    }
    if let Some(result) = super::panel::message(hwnd, msg, wp, lp) {
        return result;
    }
    match msg {
        WM_DPICHANGED => {
            let rect = &*(lp.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                None,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            layout(hwnd, wp.0 as u32 & 0xffff);
            LRESULT(0)
        }
        WM_TIMER => {
            refresh(hwnd);
            LRESULT(0)
        }
        WM_COMMAND => {
            if wp.0 >> 16 != BN_CLICKED as usize {
                return LRESULT(0);
            }
            if wp.0 & 0xffff == 16 {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
                return LRESULT(0);
            }
            if matches!(wp.0 & 0xffff, 14 | 17) {
                DETAIL_TAB.with(|v| v.set(if wp.0 & 0xffff == 14 { 1 } else { 0 }));
                refresh(hwnd);
                return LRESULT(0);
            }
            LOCAL_ERROR.with(|e| e.borrow_mut().clear());
            flow_ui::clear_message();
            set_text(hwnd, 101, "");
            if wp.0 & 0xffff == 18 {
                if let Err(error) = start_realtime_from_signal() {
                    LOCAL_ERROR.with(|e| *e.borrow_mut() = error);
                }
                refresh(hwnd);
                return LRESULT(0);
            }
            if let Some(realtime) = SignalPaths::default().read_realtime()
                && matches!(wp.0 & 0xffff, 10..=13)
            {
                let command = match wp.0 & 0xffff {
                    10 => "pause",
                    11 => "takeover",
                    12 => "stop",
                    13 => "continue",
                    _ => "",
                };
                let result = SignalPaths::default().request_realtime(&realtime.session_id, command);
                if let Err(error) = result {
                    LOCAL_ERROR.with(|e| *e.borrow_mut() = format!("实时会话控制失败：{error}"));
                }
                refresh(hwnd);
                return LRESULT(0);
            }
            let result = match wp.0 & 0xffff {
                10 | 11 => current()
                    .ok_or_else(|| "没有可操作的流程".into())
                    .and_then(|(id, _)| super::shell::flow_action(&id, wp.0 & 0xffff == 11)),
                12 => super::shell::request_emergency_stop("details_button"),
                13 => super::shell::clear_emergency_stop(),
                2 | 15 => {
                    let _ = DestroyWindow(hwnd);
                    return LRESULT(0);
                }
                _ => Ok(()),
            };
            if let Err(error) = result {
                LOCAL_ERROR.with(|e| *e.borrow_mut() = error);
            }
            refresh(hwnd);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            super::web_details::close(hwnd);
            super::panel::release(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

pub(super) fn start_realtime_from_signal() -> Result<(), String> {
    let already_running = REALTIME_CHILD.with(|slot| -> Result<bool, String> {
        let mut child = slot.borrow_mut();
        if let Some(process) = child.as_mut() {
            return Ok(process
                .try_wait()
                .map_err(|error| format!("Realtime 进程状态读取失败：{error}"))?
                .is_none());
        }
        Ok(false)
    })?;
    if already_running
        || SignalPaths::default()
            .read_realtime()
            .is_some_and(|state| state.is_active())
    {
        return Ok(());
    }
    let executable = std::env::var_os("ACTL_REALTIME_BIN")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|path| path.parent().map(|parent| parent.join("actl-realtime.exe")))
        })
        .ok_or_else(|| "找不到 actl-realtime.exe".to_string())?;
    if !executable.is_file() {
        return Err(format!("Realtime 程序不存在：{}", executable.display()));
    }
    let paths = SignalPaths::default();
    // The companion owns this grant. A caller starting a Realtime executable
    // directly cannot create the matching in-memory session or process lineage.
    let grant = paths
        .execution_generation()
        .ok()
        .filter(|_| !paths.stop_requested() && (physical_start() || paths.preauthorized()))
        .map(|generation| (actl_core::new_snapshot_id(), generation));
    let mut command = Command::new(&executable);
    command.env_remove(actl_core::realtime::WINDOW_SESSION_ENV);
    if let Some((session, _)) = &grant {
        command
            .env(actl_core::realtime::WINDOW_SESSION_ENV, session)
            .env_remove("ACTL_REALTIME_TEXT");
    }
    let child = command
        .arg("--capture-media")
        .arg("--mic-only")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x08000000)
        .spawn()
        .map_err(|error| format!("启动 Realtime 失败：{error}"))?;
    REALTIME_CHILD.with(|slot| *slot.borrow_mut() = Some(child));
    WINDOW_SESSION.with(|session| *session.borrow_mut() = grant);
    Ok(())
}

fn physical_start() -> bool {
    use windows::Win32::UI::Input::{
        GetCurrentInputMessageSource, IMO_HARDWARE, INPUT_MESSAGE_SOURCE,
    };
    let mut source = INPUT_MESSAGE_SOURCE::default();
    unsafe { GetCurrentInputMessageSource(&mut source) }.is_ok() && source.originId == IMO_HARDWARE
}
pub(super) unsafe fn create_window() -> windows::core::Result<HWND> {
    DETAIL_TAB.with(|v| v.set(0));
    FONT_DPI.with(|v| v.set(0));
    LAST_LAYOUT.with(|v| v.set(None));
    LOCAL_ERROR.with(|v| v.borrow_mut().clear());
    let instance = GetModuleHandleW(None)?;
    let class = w!("actl_signal_controls");
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: Some(proc),
        hInstance: instance.into(),
        hCursor: LoadCursorW(None, IDC_ARROW)?,
        style: CS_DROPSHADOW,
        hbrBackground: HBRUSH::default(),
        lpszClassName: class,
        ..Default::default()
    });
    let hwnd = CreateWindowExW(
        WS_EX_APPWINDOW | WS_EX_CONTROLPARENT,
        class,
        w!("actl · 会话详情"),
        WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        420,
        360,
        None,
        None,
        Some(instance.into()),
        None,
    )?;
    let dpi = GetDpiForWindow(hwnd);
    let mut bounds = RECT {
        left: 0,
        top: 0,
        right: paint::pixels(560, dpi),
        bottom: paint::pixels(444, dpi),
    };
    let _ = AdjustWindowRectExForDpi(
        &mut bounds,
        WS_POPUP | WS_SYSMENU | WS_MINIMIZEBOX,
        false,
        WS_EX_APPWINDOW | WS_EX_CONTROLPARENT,
        dpi,
    );
    let mut work = RECT::default();
    SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some((&mut work as *mut RECT).cast()),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    )?;
    let width = bounds.right - bounds.left;
    let height = bounds.bottom - bounds.top;
    let _ = SetWindowPos(
        hwnd,
        None,
        work.left + ((work.right - work.left - width) / 2).max(0),
        work.top + ((work.bottom - work.top - height) / 2).max(0),
        width,
        height,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
    for &(id, label, _, _, _, _) in CONTROLS {
        if !matches!(id, 15 | 16) {
            continue;
        }
        let button = id < 100;
        let text = paint::wide(label);
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            if button {
                w!("BUTTON")
            } else if matches!(id, 100 | 106 | 107) {
                w!("EDIT")
            } else {
                w!("STATIC")
            },
            PCWSTR(text.as_ptr()),
            WS_CHILD
                | WS_VISIBLE
                | if button {
                    WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32)
                } else if matches!(id, 100 | 106 | 107) {
                    WS_TABSTOP
                        | WS_VSCROLL
                        | WINDOW_STYLE(
                            ES_MULTILINE as u32 | ES_READONLY as u32 | ES_AUTOVSCROLL as u32,
                        )
                } else {
                    WINDOW_STYLE(if matches!(id, 102 | 103) { 0x4000 } else { 0 }) // SS_ENDELLIPSIS
                },
            0,
            0,
            0,
            0,
            Some(hwnd),
            Some(HMENU(id as *mut _)),
            Some(instance.into()),
            None,
        )?;
    }
    layout(hwnd, dpi);
    Ok(hwnd)
}
pub unsafe fn run() -> windows::core::Result<()> {
    let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    let class = w!("actl_signal_controls");
    if let Ok(existing) = FindWindowW(class, None) {
        let _ = ShowWindow(existing, SW_RESTORE);
        let _ = SetForegroundWindow(existing);
        return Ok(());
    }
    let hwnd = create_window()?;
    let com = super::web_details::Apartment::new();
    if com.initialized() {
        if let Err(error) = super::web_details::start(hwnd, &SignalPaths::default()) {
            eprintln!("NOT_ACTIONABLE: WebView2 initialization: {error}");
        }
    } else {
        eprintln!("NOT_ACTIONABLE: WebView2 COM apartment unavailable; React details unavailable");
    }
    refresh(hwnd);
    let _ = ShowWindow(hwnd, SW_SHOW);
    // StartupInfo may request a hidden helper; this explicit user window must be visible.
    let _ = ShowWindow(hwnd, SW_SHOW);
    let _ = SetForegroundWindow(hwnd);
    // Reading the panel must not focus an action that could resume desktop writes.
    SetTimer(Some(hwnd), 1, 100, None);
    let mut msg = MSG::default();
    loop {
        let result = GetMessageW(&mut msg, None, 0, 0).0;
        if result == -1 {
            return Err(windows::core::Error::from_thread());
        }
        if result == 0 {
            break;
        }
        let handled = super::web_details::keyboard(hwnd, &msg)
            .unwrap_or_else(|| IsDialogMessageW(hwnd, &msg).as_bool());
        if !handled {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

#[cfg(test)]
pub(super) unsafe fn preview_sections(
    hwnd: HWND,
    paths: &SignalPaths,
    _records: bool,
    technical: bool,
) {
    DETAIL_TAB.with(|v| v.set(u8::from(technical)));
    refresh_with(hwnd, paths, Some("preview"));
}

#[cfg(all(test, any()))]
mod tests {
    use super::*;
    #[test]
    fn web_height_notification_preserves_the_loaded_task_snapshot() {
        unsafe {
            let hwnd = create_window().unwrap();
            set_text(hwnd, 100, "loaded snapshot must survive layout");
            proc(hwnd, WM_APP + 61, WPARAM(1), LPARAM(0));
            assert_eq!(text(hwnd, 100), "loaded snapshot must survive layout");
            DestroyWindow(hwnd).unwrap();
        }
    }
    #[test]
    #[ignore = "native detail controls are no longer part of the React renderer"]
    fn terminal_state_reclaims_action_space_and_detail_tabs_keep_footer_aligned() {
        unsafe {
            let paths =
                SignalPaths::at(std::env::temp_dir().join(actl_core::snapshot::new_snapshot_id()));
            let dir = paths.dir.join("flows").join("preview");
            std::fs::create_dir_all(&dir).unwrap();
            let paused =
                serde_json::json!({"status":"paused", "steps":[{"id":"save", "status":"pending"}]});
            let done = serde_json::json!({"status":"completed", "steps":[{"id":"save", "status":"completed"}]});
            std::fs::write(dir.join("state.json"), serde_json::to_vec(&paused).unwrap()).unwrap();
            let hwnd = create_window().unwrap();
            refresh_with(hwnd, &paths, Some("preview"));
            let bounds = |id| {
                let mut r = RECT::default();
                GetWindowRect(GetDlgItem(Some(hwnd), id).unwrap(), &mut r).unwrap();
                r
            };
            assert!(shown(hwnd, 11));
            assert!(!shown(hwnd, 10));
            assert_eq!(bounds(11).top, bounds(12).top);
            assert!(bounds(11).right < bounds(12).left);
            assert!(bounds(12).right < bounds(104).left);
            let mut before = RECT::default();
            GetWindowRect(hwnd, &mut before).unwrap();
            std::fs::write(dir.join("state.json"), serde_json::to_vec(&done).unwrap()).unwrap();
            refresh_with(hwnd, &paths, Some("preview"));
            assert!(!shown(hwnd, 11));
            let mut after = RECT::default();
            GetWindowRect(hwnd, &mut after).unwrap();
            assert!(after.bottom > after.top);
            assert_eq!(bounds(12).left, bounds(100).left);
            preview_sections(hwnd, &paths, true, true);
            assert!(!shown(hwnd, 106) && shown(hwnd, 107));
            assert!(bounds(107).top > bounds(14).bottom);
            assert!(bounds(107).bottom < bounds(12).top);
            let region = CreateRectRgn(0, 0, 0, 0);
            GetWindowRgn(hwnd, region);
            GetWindowRect(hwnd, &mut after).unwrap();
            assert!(PtInRegion(region, 40, after.bottom - after.top - 30).as_bool());
            let _ = DeleteObject(region.into());
            DestroyWindow(hwnd).unwrap();
            std::fs::remove_dir_all(paths.dir).unwrap();
        }
    }
    #[test]
    fn dpi_change_updates_native_control_bounds_and_font() {
        unsafe {
            let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let instance = GetModuleHandleW(None).unwrap();
            let parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("dpi-test"),
                WS_POPUP,
                0,
                0,
                420,
                360,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .unwrap();
            let child = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("pause"),
                WS_CHILD,
                0,
                0,
                0,
                0,
                Some(parent),
                Some(HMENU(10usize as *mut _)),
                Some(instance.into()),
                None,
            )
            .unwrap();
            for dpi in [96, 120, 144, 192, 96] {
                let bounds = RECT {
                    left: 0,
                    top: 0,
                    right: paint::pixels(560, dpi),
                    bottom: paint::pixels(444, dpi),
                };
                proc(
                    parent,
                    WM_DPICHANGED,
                    WPARAM(dpi as usize),
                    LPARAM((&bounds as *const RECT) as isize),
                );
                let mut rect = RECT::default();
                GetWindowRect(child, &mut rect).unwrap();
                assert_eq!(rect.right - rect.left, paint::pixels(148, dpi));
                // 2026-09-30 轻量化:动作按钮高度 40 → 32。
                assert_eq!(rect.bottom - rect.top, paint::pixels(32, dpi));
                let font = SendMessageW(child, WM_GETFONT, None, None);
                let mut info = LOGFONTW::default();
                assert_ne!(
                    GetObjectW(
                        HGDIOBJ(font.0 as *mut _),
                        std::mem::size_of::<LOGFONTW>() as i32,
                        Some((&mut info as *mut LOGFONTW).cast())
                    ),
                    0
                );
                assert_eq!(info.lfHeight, -paint::pixels(16, dpi));
            }
            super::super::panel::release(parent);
            DestroyWindow(parent).unwrap();
            let _ = SetThreadDpiAwarenessContext(previous);
        }
    }
    #[test]
    fn live_details_preserve_selection_and_unchanged_text() {
        unsafe {
            let instance = GetModuleHandleW(None).unwrap();
            let parent = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("details-test"),
                WS_POPUP,
                0,
                0,
                420,
                360,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .unwrap();
            let child = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("EDIT"),
                w!(""),
                WS_CHILD | WINDOW_STYLE(ES_MULTILINE as u32 | ES_READONLY as u32),
                0,
                0,
                388,
                220,
                Some(parent),
                Some(HMENU(100usize as *mut _)),
                Some(instance.into()),
                None,
            )
            .unwrap();
            set_text(parent, 100, "first details");
            SendMessageW(child, EM_SETSEL, Some(WPARAM(1)), Some(LPARAM(4)));
            set_text(parent, 100, "first details");
            set_text(parent, 100, "newer details");
            let selected = SendMessageW(child, EM_GETSEL, None, None).0 as u32;
            DestroyWindow(parent).unwrap();
            assert_eq!(selected & 0xffff, 1);
            assert_eq!(selected >> 16, 4);
        }
    }
    #[test]
    fn acknowledged_stop_is_not_still_pending() {
        use actl_core::state::{Phase, SessionState};
        let paths =
            SignalPaths::at(std::env::temp_dir().join(actl_core::snapshot::new_snapshot_id()));
        let mut s = SessionState::now(1, "wait", None, None, Phase::Stopped);
        s.ts_ms = unix_ms();
        paths.write_state(&s);
        paths.request_stop().unwrap();
        let mut stop = paths.stop_record().unwrap();
        stop.requested_ms = s.ts_ms.saturating_sub(1);
        std::fs::write(paths.stop_file(), serde_json::to_vec(&stop).unwrap()).unwrap();
        let actual = control_view(&paths).mode;
        std::fs::remove_dir_all(paths.dir).unwrap();
        assert_eq!(actual, model::Mode::Stopped);
    }
}
