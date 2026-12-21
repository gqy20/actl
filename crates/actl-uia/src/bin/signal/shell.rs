use super::{model, overlay, paint};
use actl_core::activity::{ActionCursor, ActionPhase};
use actl_core::state::{SignalPaths, unix_ms};
use actl_uia::display_support::{CAPTURE_HIDE, CAPTURE_RESTORE};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

static PRESSED: Mutex<Option<model::Control>> = Mutex::new(None);
static REALTIME_PENDING: Mutex<Option<(model::Control, u64)>> = Mutex::new(None);
static VIEW: Mutex<Option<model::View>> = Mutex::new(None);
static REQUEST_MESSAGE: Mutex<String> = Mutex::new(String::new());
static MENU_FLOW: Mutex<Option<(String, bool)>> = Mutex::new(None);
/// 菜单打开时录制项的(1-based 序号, 是否为"开始")——序号随前置动态项
/// (流程暂停/继续)有无而漂移,menu_action 按存储序号匹配(menu() 同轮写入)。
static MENU_RECORD: Mutex<Option<(usize, bool)>> = Mutex::new(None);
/// 「关闭」恒在菜单末位(撤销授权+发布 closed 租约+退出,居中易误触中断
/// 会话);序号随前置动态项(流程/录制)有无漂移,menu_action 按存储序号
/// 匹配(menu() 同轮写入)。
static MENU_CLOSE: Mutex<Option<usize>> = Mutex::new(None);
static MENU_REALTIME: Mutex<Option<usize>> = Mutex::new(None);
static CURSOR: Mutex<Option<ActionCursor>> = Mutex::new(None);
static PREPARING: Mutex<String> = Mutex::new(String::new());
static CAPTURES: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static WAS_VISIBLE: AtomicBool = AtomicBool::new(false);
static HOTKEY: AtomicBool = AtomicBool::new(false);
static STOP_HOVERED: AtomicBool = AtomicBool::new(false);
static DRAG_STOP: AtomicBool = AtomicBool::new(false);
static FRAME_READY: AtomicBool = AtomicBool::new(false);
static EXPANDED: AtomicBool = AtomicBool::new(false);
/// 悬浮槽位(paint::HOVER_*)、进入时间与当前打开卡片的归属槽位。
static HOVER_SLOT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static HOVER_SINCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static HOVER_CARD: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// 光标当前落在哪个悬浮槽位(100ms 轮询,无 TrackMouseEvent 依赖)。
unsafe fn hover_slot(hwnd: HWND) -> u8 {
    let mut pointer = POINT::default();
    let mut bounds = RECT::default();
    if !GetCursorPos(&mut pointer).is_ok()
        || !GetClientRect(hwnd, &mut bounds).is_ok()
        || !ScreenToClient(hwnd, &mut pointer).as_bool()
        || pointer.x < 0
        || pointer.y < 0
        || pointer.x >= bounds.right
        || pointer.y >= bounds.bottom
    {
        return paint::HOVER_NONE;
    }
    let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
    let px = |v: i32| paint::pixels(v, dpi);
    // 右缘锚定簇随宽度移动;第二行(步骤链区)整行按空白区处理。
    let bounds_w = bounds.right - bounds.left;
    let expanded = bounds_w > px(paint::WIDTH + 40);
    if expanded && pointer.y >= px(paint::HEIGHT) {
        return paint::HOVER_BODY;
    }
    match control_at(hwnd, pointer.x, pointer.y) {
        Some(model::Control::RealtimeStart) => return paint::HOVER_MIC,
        Some(_) => return paint::HOVER_BUTTON,
        None => {}
    }
    match pointer.x {
        x if !expanded && x >= px(8) && x < px(24) => paint::HOVER_DOT,
        // 非拖拽手柄的空白区承载信息卡;手柄区不打扰拖拽(悬浮无卡,点击切换展开)。
        x if x >= px(181) => paint::HOVER_BODY,
        _ => paint::HOVER_NONE,
    }
}

unsafe fn control_at(hwnd: HWND, x: i32, y: i32) -> Option<model::Control> {
    let mut bounds = RECT::default();
    GetClientRect(hwnd, &mut bounds).ok()?;
    let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
    let expanded = EXPANDED.load(Ordering::Relaxed);
    let view = VIEW.lock().ok()?;
    let view = view.as_ref()?;
    match paint::button_slot(x, y, bounds.right - bounds.left, dpi, view, expanded) {
        paint::HOVER_MIC => Some(model::Control::RealtimeStart),
        paint::HOVER_BUTTON => Some(view.control.clone()),
        _ => None,
    }
}

/// 两行展开/收回:高度两行 + 宽度 1.5 倍,右缘锚定(向左扩展);不激活不抢焦点;
/// 再次点击切换,不自动收回。
unsafe fn set_expanded(hwnd: HWND, on: bool) {
    EXPANDED.store(on, Ordering::Relaxed);
    let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
    let h = paint::pixels(if on { paint::HEIGHT_EXT } else { paint::HEIGHT }, dpi);
    let w = paint::pixels(if on { paint::WIDTH_EXT } else { paint::WIDTH }, dpi);
    let mut rc = RECT::default();
    let _ = GetWindowRect(hwnd, &mut rc);
    let _ = SetWindowPos(
        hwnd,
        None,
        rc.right - w,
        rc.top,
        w,
        h,
        SWP_NOZORDER | SWP_NOACTIVATE,
    );
    let _ = InvalidateRect(Some(hwnd), None, false);
}
static TRAY_ICON: Mutex<Option<(usize, i32, u32)>> = Mutex::new(None);
static EPOCH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

// Normal replacement is distinct from user close. Older displays do not acknowledge
// this message; never fall back to WM_CLOSE or clear a pre-existing stop request.
const REPLACE_CLOSE: u32 = WM_APP + 45;

fn allow_close(_paths: &SignalPaths, message: u32, input_busy: Option<bool>) -> bool {
    message == WM_CLOSE || (message == REPLACE_CLOSE && input_busy == Some(false))
}

pub(super) fn request_emergency_stop(source: &str) -> Result<(), String> {
    super::handoff::revoke();
    let lease = SignalPaths::default().display_lease();
    let paths = SignalPaths::default();
    if let Some(realtime) = paths.read_realtime() {
        let _ = paths.request_realtime(&realtime.session_id, "stop");
    }
    paths
        .request_stop_from(
            source,
            EPOCH
                .get()
                .map(String::as_str)
                .or_else(|| lease.as_ref().map(|l| l.epoch.as_str())),
        )
        .map_err(|e| format!("INTERNAL：{}", e.message))
}

pub(super) fn clear_emergency_stop() -> Result<(), String> {
    super::handoff::revoke();
    actl_uia::display_gate::recover_execution()
        .map(|_| ())
        .map_err(|e| e.message)
}

fn publish_lease(paths: &SignalPaths, state: &str) {
    let lease = actl_core::display::DisplayLease {
        protocol: actl_core::display::DISPLAY_PROTOCOL,
        build: env!("CARGO_PKG_VERSION").into(),
        pid: std::process::id(),
        epoch: EPOCH
            .get_or_init(actl_core::snapshot::new_snapshot_id)
            .clone(),
        state: state.into(),
        ts_ms: unix_ms(),
    };
    let _ = paths.write_display("display.json", &lease);
    if state != "closed" {
        super::input_sampler::start(paths, &lease.epoch);
    }
}

pub(super) fn stop_timestamp(paths: &SignalPaths) -> Option<u64> {
    paths.stop_timestamp()
}

// Filesystem snapshots arrive on a worker; the window thread only takes the latest value.
fn call_snapshot() -> (Vec<actl_core::state::SessionState>, Option<String>) {
    type Snapshot = (Vec<actl_core::state::SessionState>, Option<String>);
    static CACHE: std::sync::OnceLock<std::sync::Arc<Mutex<Snapshot>>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        let cache = std::sync::Arc::new(Mutex::new((vec![], None)));
        let output = cache.clone();
        if std::thread::Builder::new()
            .name("signal-history-retention".into())
            .spawn(|| {
                loop {
                    if let Err(error) = actl_core::history::maintain(&SignalPaths::default().dir) {
                        eprintln!("INTERNAL: display history retention failed: {error}");
                    }
                    std::thread::sleep(actl_core::history::RETENTION_INTERVAL);
                }
            })
            .is_err()
        {
            eprintln!("INTERNAL: cannot start display history retention");
        }
        if std::thread::Builder::new()
            .name("signal-state-reader".into())
            .spawn(move || {
                loop {
                    let paths = SignalPaths::default();
                    let mut states = paths.read_calls();
                    super::flow_display::retain(&paths, &mut states);
                    let fallback = model::selected(&states, unix_ms())
                        .and_then(|s| s.workflow.as_ref())
                        .filter(|f| actl_core::history::valid_id(&f.run_id))
                        .is_none()
                        .then(|| super::flow_ui::discover(&paths))
                        .flatten();
                    if let Ok(mut latest) = output.lock() {
                        *latest = (states, fallback);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            })
            .is_err()
        {
            eprintln!("INTERNAL: cannot start display state reader");
        }
        cache
    });
    cache
        .lock()
        .map(|states| states.clone())
        .unwrap_or_default()
}
unsafe fn tick(hwnd: HWND) {
    let _trace = actl_core::trace::scope("signal.tick");
    let slot = hover_slot(hwnd);
    let slot_entered = HOVER_SLOT.swap(slot, Ordering::Relaxed) != slot;
    if slot_entered {
        HOVER_SINCE.store(unix_ms(), Ordering::Relaxed);
    }
    let hovered = slot == paint::HOVER_BUTTON;
    if slot_entered || STOP_HOVERED.swap(hovered, Ordering::Relaxed) != hovered {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    let paths = SignalPaths::default();
    let now = unix_ms();
    super::controls::refresh_live(hwnd, &paths);
    let (states, fallback_flow) = call_snapshot();
    let stop = stop_timestamp(&paths);
    let mut v = model::view(&states, now, stop, actl_uia::display_support::input_busy());
    let desktop_view = v.clone();
    v = model::with_realtime(&paths, v);
    if let Ok(mut pending) = REALTIME_PENDING.lock()
        && let Some((control, requested_ms)) = pending.as_ref()
    {
        let waiting = match control {
            model::Control::RealtimeStart => v.realtime_motion.is_none(),
            _ => control == &v.control,
        };
        let limit = if *control == model::Control::RealtimeStart {
            8000
        } else {
            3500
        };
        if !waiting || now.saturating_sub(*requested_ms) >= limit {
            *pending = None;
        } else {
            v.label = match control {
                model::Control::RealtimeStart => "正在连接",
                model::Control::RealtimePause { .. } => "正在暂停",
                _ => "正在继续",
            }
            .into();
            v.realtime_motion = Some(model::RealtimeMotion::Pending);
        }
    }
    v.details.push_str(&paths.stop_details());
    // 常驻预授权的可见性补偿:青色描边(paint 层)+ 窗口标题文字版;正文不再加前缀。
    super::paint::set_preauth(paths.preauthorized());
    // 展开态第二行步骤链:当前绑定流程的步骤列表;无流程时清空(回落最近调用摘要)。
    // 真机验收发现的孤儿化:最近调用的流程完成后 visible-flow 指向 completed,
    // 更早的暂停流程从显示与探测中消失——绑定回落到 discover(唯一未完结流程)。
    let bound_flow = model::selected(&states, now)
        .and_then(|s| {
            s.workflow
                .as_ref()
                .map(|f| f.run_id.clone())
                .filter(|id| actl_core::history::valid_id(id))
        })
        .or(fallback_flow);
    let bound_state = bound_flow
        .as_deref()
        .and_then(|id| super::flow_ui::read(&paths, id));
    let plan = bound_flow
        .as_deref()
        .and_then(|id| super::ui_text::plan(&paths, id));
    let progress = bound_flow.as_deref().map(|id| {
        super::flow_ui::read(&paths, id)
            .map(|s| super::ui_text::strip_progress(&s, plan.as_ref()))
            .unwrap_or_else(|| "步骤状态未确认".into())
    });
    super::paint::set_progress(progress.unwrap_or_default());
    // 批次4:修复检测探测(5s 静默跑阻塞步骤的 before/verify)——点亮"什么时候
    // 可以点继续";auto_resume 仅在流程显式声明、Retriable 且预算内时派发,
    // 且急停/损坏代次在场绝不派发。
    if let Some((id, verdict)) = super::probe::tick(
        &paths,
        bound_flow.as_deref(),
        bound_state.as_ref().and_then(|s| s["status"].as_str()),
        bound_state.as_ref().and_then(|s| s["reason"].as_str()),
        bound_state
            .as_ref()
            .and_then(|s| s["updated_ms"].as_u64())
            .unwrap_or(0),
        plan.as_ref(),
    ) {
        let declared = bound_flow.as_deref() == Some(id.as_str())
            && plan
                .as_ref()
                .is_some_and(|p| p["auto_resume"] == "action_failed");
        match verdict {
            super::probe::Verdict::Retriable => {
                // 先核验派发前置(真实代次/无急停),再扣预算,最后派发——
                // 真机验收发现:预算不得在派发失败时消耗,generation 必须传真实值
                // (曾把标记串当 generation 传给子进程,flow-resume 代次校验即败)。
                let generation = paths.execution_generation().ok();
                if declared
                    && generation.is_some()
                    && !paths.stop_requested()
                    && super::probe::consume_auto_resume(&paths, &id, true, verdict)
                    && super::flow_ui::request_with_auto(
                        &id,
                        true,
                        generation.as_deref().unwrap(),
                        true,
                    )
                    .is_ok()
                {
                    super::probe::record(&paths, &id, "auto_resume", &serde_json::json!({}));
                } else {
                    v.label = "障碍已清除 · 可重试".into();
                    v.details.push_str(
                        "\n探测显示失败步骤的前置条件已满足；点「已修复，重试继续」将重发该步动作",
                    );
                }
            }
            super::probe::Verdict::AlreadyDone => {
                v.label = "结果已存在 · 继续前请核对".into();
                v.details.push_str(
                    "\n探测显示该步后置条件已满足（可能是你手动完成了这步）；重发动作可能重复生效，请先核对",
                );
            }
            super::probe::Verdict::Pending => {}
        }
    }
    if matches!(
        v.mode,
        model::Mode::Running | model::Mode::Background | model::Mode::Desktop
    ) && let Some(flow) = model::selected(&states, now).and_then(|s| s.workflow.as_ref())
        && actl_core::history::valid_id(&flow.run_id)
        && let Ok(meta) = std::fs::metadata(
            paths
                .dir
                .join("flows")
                .join(&flow.run_id)
                .join("pause-requested"),
        )
    {
        // 批次2①③:带阻塞步骤与已等待时长,超阈值(~5s)附急停教育(不自动升级,
        // 保留用户意图);标签不带耗时,防托盘图标每秒重建。
        let elapsed = meta
            .modified()
            .map_or(0, |t| t.elapsed().map_or(0, |d| d.as_secs()));
        let (mode, label, details) = model::pause_pending_view(
            flow.step_id.as_deref(),
            elapsed,
            HOTKEY.load(Ordering::Relaxed),
        );
        v.mode = mode;
        v.label = label;
        v.details.push_str(&format!("\n{details}"));
    }
    if stop.is_none() {
        DRAG_STOP.store(false, Ordering::Relaxed);
    }
    if DRAG_STOP.load(Ordering::Relaxed) {
        v.label = "移动状态条 · 已请求暂停".into();
        v.details.push_str("\n移动后已请求暂停；继续时请重新确认");
    }
    let request_message = super::flow_ui::message();
    if !request_message.is_empty() {
        v.details.push_str(&format!("\n{request_message}"));
        let is_new = REQUEST_MESSAGE
            .lock()
            .map(|mut old| {
                let changed = *old != request_message;
                *old = request_message.clone();
                changed
            })
            .unwrap_or(false);
        if is_new && request_message.contains('：') {
            super::popup::show(
                hwnd,
                vec!["流程操作未完成".into(), request_message.clone()],
                false,
            );
        }
    }
    // 录制反馈(details 行 + 错误弹窗,flow_ui 同模式)。
    let record_message = super::record_ui::message();
    if !record_message.is_empty() {
        v.details.push_str(&format!("\n{record_message}"));
        let is_new = REQUEST_MESSAGE
            .lock()
            .map(|mut old| {
                let changed = *old != record_message;
                *old = record_message.clone();
                changed
            })
            .unwrap_or(false);
        if is_new && record_message.contains('：') {
            super::popup::show(
                hwnd,
                vec!["录制操作未完成".into(), record_message.clone()],
                false,
            );
        }
    }
    // 录制中状态(docs/76 §9:信号条有明确提示,反后台录制)——tick 轮询发现,
    // label 前缀触发标题/托盘/条面刷新;会话结束(停止/上限)自动回落。
    if super::record_ui::active_session(&paths).is_some() && !v.label.contains("录制中") {
        v.label = format!("录制中·{}", v.label);
    }
    // 标题/图标只在四要素变化时更新;展开行内容(second/elapsed)变化只触发重绘,
    // 避免运行中每秒重建托盘图标。
    let (changed, content) = if let Ok(mut old) = VIEW.lock() {
        let changed = old.as_ref().is_none_or(|o| {
            o.mode != v.mode
                || o.label != v.label
                || o.effects != v.effects
                || o.control != v.control
                || o.realtime_motion != v.realtime_motion
        });
        let content = old
            .as_ref()
            .is_none_or(|o| o.second != v.second || o.elapsed != v.elapsed);
        *old = Some(v.clone());
        (changed, content)
    } else {
        (false, false)
    };
    if changed || content {
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    let animated = paint::animations_enabled()
        && (match v.realtime_motion {
            Some(motion) => motion != model::RealtimeMotion::Still,
            None => matches!(
                v.mode,
                model::Mode::Running
                    | model::Mode::Background
                    | model::Mode::Preparing
                    | model::Mode::Desktop
                    | model::Mode::Paused
                    | model::Mode::Waiting
                    | model::Mode::Partial
                    | model::Mode::Blocked
                    | model::Mode::StopRequested
            ),
        });
    if changed {
        let title = paint::wide(&format!(
            "actl · {}{}",
            if paths.preauthorized() {
                "自动·"
            } else {
                ""
            },
            v.label
        ));
        let _ = SetWindowTextW(hwnd, PCWSTR(title.as_ptr()));
        let mut nid = tray(hwnd);
        nid.uFlags = NIF_TIP | NIF_ICON;
        nid.hIcon = update_icon(hwnd, v.mode);
        let tip = paint::wide(&format!(
            "{}\n{}\n右键：更多",
            v.label,
            if HOTKEY.load(Ordering::Relaxed) {
                "Ctrl+Alt+F12 请求停止"
            } else {
                "右键菜单：急停"
            }
        ));
        let n = tip.len().saturating_sub(1).min(126);
        nid.szTip[..n].copy_from_slice(&tip[..n]);
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
    let suppressed = if let Ok(mut captures) = CAPTURES.lock() {
        let had = !captures.is_empty();
        captures.retain(|pid| process_alive(*pid));
        if had && captures.is_empty() && WAS_VISIBLE.load(Ordering::Relaxed) {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        !captures.is_empty()
    } else {
        true
    };
    let visible = IsWindowVisible(hwnd).as_bool() && !suppressed;
    let selected = model::selected(&states, now);
    let preparing = selected
        .filter(|s| s.phase == actl_core::state::Phase::Running)
        .and_then(|s| {
            s.action
                .as_ref()
                .filter(|a| a.phase == ActionPhase::Preparing && a.expires_ms > now)
                .map(|a| (s, a))
        });
    if visible
        && (changed
            || content
            || animated
            || slot_entered
            || preparing.is_some()
            || !FRAME_READY.load(Ordering::Relaxed))
    {
        let painted = paint::draw(hwnd, &v, slot, EXPANDED.load(Ordering::Relaxed));
        let flushed = painted && {
            let _trace = actl_core::trace::scope("signal.compositor");
            windows::Win32::Graphics::Dwm::DwmFlush().is_ok()
        };
        FRAME_READY.store(flushed, Ordering::Relaxed);
    }
    // 悬浮卡:槽位 dwell ≥500ms 触发;换槽/离开即收;按下按钮或拖拽期间不出卡;
    // 其他弹窗(菜单/详情)占用时让位,且只有悬浮卡归属者能撤自己。
    let card = if slot != 0
        && !slot_entered
        && unix_ms().saturating_sub(HOVER_SINCE.load(Ordering::Relaxed)) >= 500
        && PRESSED.lock().map(|p| p.is_none()).unwrap_or(true)
        && !DRAG_STOP.load(Ordering::Relaxed)
        && (!super::popup::any_open() || super::popup::shown_by_hover())
    {
        hover_card(slot, &v, &paths, &states, now)
    } else {
        None
    };
    if let Some(lines) = card {
        if HOVER_CARD.load(Ordering::Relaxed) != slot {
            super::popup::show_hover(hwnd, lines);
            HOVER_CARD.store(slot, Ordering::Relaxed);
        }
    } else if HOVER_CARD.load(Ordering::Relaxed) != 0 {
        if super::popup::shown_by_hover() && (slot == 0 || slot_entered) {
            super::popup::hide();
        }
        if !super::popup::shown_by_hover() {
            // 弹窗已被菜单/详情接管或自行关闭:放弃归属,不再补卡。
            HOVER_CARD.store(0, Ordering::Relaxed);
        }
    }
    let ready = visible
        && FRAME_READY.load(Ordering::Relaxed)
        && actl_uia::display_support::surface_exposed(hwnd);
    publish_lease(
        &paths,
        if suppressed {
            "capture"
        } else if ready {
            "ready"
        } else {
            "hidden"
        },
    );
    if ready
        && stop.is_none()
        && let Some((s, a)) = preparing
        && s.call_id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        && !s.call_id.is_empty()
    {
        let ack = actl_core::display::DisplayAck {
            epoch: EPOCH
                .get_or_init(actl_core::snapshot::new_snapshot_id)
                .clone(),
            call_id: s.call_id.clone(),
            action_id: a.id,
            ts_ms: unix_ms(),
        };
        let _ = paths.write_display(&format!("ack-{}.json", s.call_id), &ack);
    }
    if visible {
        let _ = std::fs::write(paths.dir.join("display-live"), now.to_string());
    } else {
        let _ = std::fs::remove_file(paths.dir.join("display-live"));
    }
    let events = CURSOR
        .lock()
        .ok()
        .map(|mut c| {
            c.get_or_insert_with(|| ActionCursor::new(now))
                .take(&states, now)
        })
        .unwrap_or_default();
    if suppressed || !visible {
        crate::action_flash::update(&paths, &states, now, false);
        overlay::hide();
        super::perimeter::hide();
        return;
    }
    let border_view = if v.realtime_motion.is_some() {
        &desktop_view
    } else {
        &v
    };
    super::perimeter::update(hwnd, border_view, &states, now, ready);
    crate::action_flash::update(&paths, &states, now, true);
    let key = preparing
        .map(|(s, a)| format!("{}:{}", s.call_id, a.id))
        .unwrap_or_default();
    let changed = if let Ok(mut old) = PREPARING.lock() {
        let changed = *old != key;
        *old = key;
        changed
    } else {
        false
    };
    if changed {
        overlay::hide();
        if let Some((_, a)) = preparing {
            overlay::show(a);
        }
    }
    // Coalesce bursts to the most recent delivered spatial action; never accumulate a screenful.
    if let Some(a) = events
        .iter()
        .rev()
        .find(|a| a.target.point.is_some() || a.target.bounds.is_some())
    {
        overlay::show(a);
    }
}

unsafe fn process_alive(pid: u32) -> bool {
    use windows::Win32::System::Threading::*;
    match OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
        Ok(h) => {
            let alive = WaitForSingleObject(h, 0) != WAIT_OBJECT_0;
            let _ = CloseHandle(h);
            alive
        }
        Err(e) => e.code() != windows::core::HRESULT::from_win32(87),
    }
}

unsafe fn tray(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    }
}

unsafe fn update_icon(hwnd: HWND, mode: model::Mode) -> HICON {
    let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
    let size = windows::Win32::UI::HiDpi::GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16);
    let color = match mode {
        model::Mode::Failed | model::Mode::Blocked => 0xE59188,
        model::Mode::StopRequested
        | model::Mode::Preparing
        | model::Mode::Partial
        | model::Mode::Desktop
        | model::Mode::Paused
        | model::Mode::Waiting => 0xD4B879,
        model::Mode::Done => 0x8AB698,
        model::Mode::Running | model::Mode::Background => 0x93B4CA,
        _ => 0xB4BAC0,
    };
    let Ok(mut old) = TRAY_ICON.lock() else {
        return HICON::default();
    };
    if let Some((icon, s, c)) = *old
        && s == size
        && c == color
    {
        return HICON(icon as *mut _);
    }
    let Ok(icon) = super::icon::create(size, color) else {
        return old.map(|v| HICON(v.0 as *mut _)).unwrap_or_default();
    };
    if let Some((handle, _, _)) = old.replace((icon.0 as usize, size, color)) {
        let _ = DestroyIcon(HICON(handle as *mut _));
    }
    icon
}

unsafe fn details(_hwnd: HWND) {
    use std::os::windows::process::CommandExt;
    if let Ok(exe) = std::env::current_exe() {
        let mut command = std::process::Command::new(exe);
        command.arg("--controls").creation_flags(0x08000000);
        if let Some(id) = super::flow_ui::discover(&SignalPaths::default()) {
            command.args(["--flow", &id]);
        }
        if command.spawn().is_err() {
            super::popup::show(_hwnd, vec!["INTERNAL：无法打开详情".into()], false);
        }
    }
}

unsafe fn menu(hwnd: HWND) {
    let paths = SignalPaths::default();
    let mut lines = vec![
        "急停".into(),
        "修复运行状态".into(),
        "会话详情".into(),
        if IsWindowVisible(hwnd).as_bool() {
            "隐藏".into()
        } else {
            "显示".into()
        },
    ];
    let flow = super::flow_ui::discover(&paths)
        .and_then(|id| super::flow_ui::read(&paths, &id).map(|state| (id, state)));
    let action = flow
        .as_ref()
        .and_then(|(id, state)| match state["status"].as_str()? {
            "running" => Some((id.clone(), false)),
            "paused" | "needs_review" => Some((id.clone(), true)),
            _ => None,
        });
    lines.push(super::ui_text::auto_label(paths.preauthorized()).into());
    if let Some((_, resume)) = &action {
        lines.push(if *resume { "继续" } else { "暂停" }.into());
    }
    if let Ok(mut stored) = MENU_FLOW.lock() {
        *stored = action;
    }
    super::flow_display::add_menu_item(&mut lines, flow.as_ref());
    let start_recording = super::record_ui::active_session(&paths).is_none();
    lines.push(if start_recording {
        "开始录制".into()
    } else {
        "停止录制".into()
    });
    if let Ok(mut stored) = MENU_RECORD.lock() {
        *stored = Some((lines.len(), start_recording)); // lines.len() = 1-based 序号
    }
    lines.push("实时会话".into());
    if let Ok(mut stored) = MENU_REALTIME.lock() {
        *stored = Some(lines.len());
    }
    lines.push("退出".into());
    if let Ok(mut stored) = MENU_CLOSE.lock() {
        *stored = Some(lines.len()); // lines.len() = 1-based 序号
    }
    super::popup::show(hwnd, lines, true);
}

unsafe fn menu_action(hwnd: HWND, cmd: usize) {
    if let Some(result) = super::flow_display::menu_action(&SignalPaths::default(), cmd) {
        if let Err(error) = result {
            super::popup::show(hwnd, vec![error], false);
        }
        tick(hwnd);
        return;
    }
    if let Some((cmd_record, start)) = MENU_RECORD.lock().ok().and_then(|slot| *slot)
        && cmd == cmd_record
    {
        if let Err(error) = super::record_ui::request(start) {
            super::popup::show(hwnd, vec!["录制操作未启动".into(), error], false);
        }
        tick(hwnd);
        return;
    }
    if let Some(cmd_close) = MENU_CLOSE.lock().ok().and_then(|slot| *slot)
        && cmd == cmd_close
    {
        super::handoff::revoke();
        publish_lease(&SignalPaths::default(), "closed");
        let _ = DestroyWindow(hwnd);
        tick(hwnd);
        return;
    }
    if let Some(cmd_realtime) = MENU_REALTIME.lock().ok().and_then(|slot| *slot)
        && cmd == cmd_realtime
    {
        if let Err(error) = super::controls::start_realtime_from_signal() {
            super::popup::show(hwnd, vec!["实时会话未启动".into(), error], false);
        }
        tick(hwnd);
        return;
    }
    match cmd {
        1 | 2 => {
            let result = if cmd == 1 {
                request_emergency_stop("menu")
            } else {
                clear_emergency_stop()
            };
            if let Err(error) = result {
                super::popup::show(hwnd, vec!["急停状态更新失败".into(), error], false);
            }
        }
        3 => details(hwnd),
        4 => {
            let _ = ShowWindow(
                hwnd,
                if IsWindowVisible(hwnd).as_bool() {
                    SW_HIDE
                } else {
                    SW_SHOWNOACTIVATE
                },
            );
        }
        5 => {
            // 预授权开关(固定第 5 项,流程操作在它之后动态追加):授予动作只发生在
            // 显示端 UI(本菜单),agent/CLI 无写入通道。关闭时立即撤销常驻同意,
            // 回到点击模式;急停在任何模式下都有效。
            let paths = SignalPaths::default();
            let next = !paths.preauthorized();
            match paths.set_preauth(next) {
                Ok(()) => {
                    if !next {
                        super::handoff::revoke();
                    }
                    super::popup::show(
                        hwnd,
                        vec![if next {
                            "预授权写入已开启：桌面写入不再要求开始；让行与急停仍然有效".into()
                        } else {
                            "预授权写入已关闭".into()
                        }],
                        false,
                    );
                }
                Err(error) => super::popup::show(
                    hwnd,
                    vec!["预授权开关写入失败".into(), error.to_string()],
                    false,
                ),
            }
        }
        6 => {
            let action = MENU_FLOW.lock().ok().and_then(|a| a.clone());
            if let Some((id, resume)) = action {
                let result = flow_action(&id, resume);
                if let Err(error) = result {
                    super::popup::show(hwnd, vec!["流程操作未完成".into(), error], false);
                }
            }
        }
        _ => {}
    }
    tick(hwnd);
}

unsafe fn primary(hwnd: HWND, control: model::Control) {
    let realtime = matches!(
        control,
        model::Control::RealtimeStart
            | model::Control::RealtimePause { .. }
            | model::Control::RealtimeTakeover { .. }
    );
    if realtime
        && REALTIME_PENDING
            .lock()
            .is_ok_and(|pending| pending.as_ref().is_some_and(|(held, _)| held == &control))
    {
        return;
    }
    let requested = realtime.then(|| control.clone());
    let result = match control {
        model::Control::Pause { call, flow } => {
            super::handoff::pause_call(&call);
            match flow {
                Some(id) => flow_action(&id, false),
                None => Ok(()),
            }
        }
        model::Control::Continue { flow } => {
            let current = VIEW
                .lock()
                .ok()
                .and_then(|v| v.as_ref().map(|v| v.control.clone()));
            if current != Some(model::Control::Continue { flow: flow.clone() }) {
                super::popup::show(hwnd, vec!["显示任务已变化，请重新查看".into()], false);
                return;
            }
            // Re-read persisted state. A stale button must never revive completed/stopped work.
            let state = super::flow_ui::read(&SignalPaths::default(), &flow);
            if !state
                .as_ref()
                .is_some_and(|s| matches!(s["status"].as_str(), Some("paused" | "needs_review")))
            {
                Err("任务状态已变化，请重新查看".into())
            } else if !state
                .as_ref()
                .is_some_and(|s| super::flow_ui::continue_ready(s, unix_ms()))
            {
                Err("刚刚暂停，请确认任务状态后再点继续".into())
            } else if super::flow_ui::pending(&flow, true) {
                Ok(())
            } else {
                let result = flow_action(&flow, true);
                if result.is_err() {
                    super::handoff::revoke();
                }
                result
            }
        }
        model::Control::RealtimePause { session_id } => SignalPaths::default()
            .request_realtime(&session_id, "pause")
            .map_err(|e| format!("实时会话暂停请求失败：{e}")),
        model::Control::RealtimeTakeover { session_id } => SignalPaths::default()
            .request_realtime(&session_id, "continue")
            .map_err(|e| format!("实时会话继续请求失败：{e}")),
        model::Control::RealtimeStart => super::controls::start_realtime_from_signal(),
        model::Control::Details => {
            details(hwnd);
            Ok(())
        }
    };
    if result.is_ok()
        && let Some(control) = requested
        && let Ok(mut pending) = REALTIME_PENDING.lock()
    {
        *pending = Some((control, unix_ms()));
    }
    if let Err(error) = result {
        super::popup::show(hwnd, vec!["任务状态未改变".into(), error], false);
    }
}

pub(super) fn flow_action(id: &str, resume: bool) -> Result<(), String> {
    let paths = SignalPaths::default();
    let generation = if resume {
        let state = super::flow_ui::read(&paths, id);
        super::flow_ui::resume_guard(state.as_ref(), unix_ms())?;
        super::flow_start::allow(id)?
    } else {
        paths.execution_generation().map_err(|e| e.message)?
    };
    super::flow_ui::request(id, resume, &generation)
}

unsafe fn place(hwnd: HWND) {
    let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
    let w = paint::pixels(
        if EXPANDED.load(Ordering::Relaxed) {
            paint::WIDTH_EXT
        } else {
            paint::WIDTH
        },
        dpi,
    );
    let h = paint::pixels(
        if EXPANDED.load(Ordering::Relaxed) {
            paint::HEIGHT_EXT
        } else {
            paint::HEIGHT
        },
        dpi,
    );
    let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !GetMonitorInfoW(monitor, &mut info).as_bool() {
        return;
    }
    let mut rc = RECT::default();
    let _ = GetWindowRect(hwnd, &mut rc);
    let x = rc.left.clamp(
        info.rcWork.left,
        (info.rcWork.right - w).max(info.rcWork.left),
    );
    let y = rc.top.clamp(
        info.rcWork.top,
        (info.rcWork.bottom - h).max(info.rcWork.top),
    );
    let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOACTIVATE | SWP_NOZORDER);
    // Rounded edges come from the premultiplied alpha bitmap, never a hard region clip.
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// 悬浮卡内容:问哪答哪——状态点=状态图例,空白区(含展开态第二行)=空闲一站式卡
/// 或图例;按钮/箭头/手柄区不出卡。
fn hover_card(
    slot: u8,
    v: &model::View,
    paths: &SignalPaths,
    states: &[actl_core::state::SessionState],
    now: u64,
) -> Option<Vec<String>> {
    if slot == paint::HOVER_MIC {
        return Some(vec![model::Control::RealtimeStart.label().into()]);
    }
    if slot == paint::HOVER_DOT {
        return Some(legend_card(v));
    }
    if slot == paint::HOVER_BODY {
        return Some(
            if matches!(v.mode, model::Mode::Idle | model::Mode::Unknown) {
                idle_card(paths, states, now)
            } else {
                legend_card(v)
            },
        );
    }
    None
}

fn legend_card(v: &model::View) -> Vec<String> {
    let (name, hint) = match v.mode {
        model::Mode::Idle => ("准备开始", "点击麦克风，语音打开、切换或关闭应用窗口"),
        model::Mode::Background => ("后台处理", "只读查询进行中，不动你的键鼠"),
        model::Mode::Running => ("运行中", "自动化正在执行"),
        model::Mode::Preparing => ("准备中", "动作预告已上屏，即将执行"),
        model::Mode::Desktop => ("桌面操作", "正在写入界面，暂勿操作"),
        model::Mode::Waiting => ("等待你", "需要开始/继续确认"),
        model::Mode::Paused => ("已暂停", "继续前先核对上一步"),
        model::Mode::Partial => ("待核对", "结果不确定，先核对再继续"),
        model::Mode::Blocked => ("受阻", "查看详情了解原因"),
        model::Mode::Failed => ("失败", "查看详情了解原因"),
        model::Mode::Done => ("完成", "调用已成功结束"),
        model::Mode::StopRequested => ("停止请求", "后续操作已阻止"),
        model::Mode::Stopped => ("已停止", "本次调用已被停止"),
        model::Mode::Unknown => ("状态未知", "观察超时或状态陈旧"),
    };
    vec![
        format!("状态 · {name}"),
        hint.into(),
        format!("右侧按钮：{}", v.control_hint),
    ]
}

/// 空闲态一站式卡:上次活动/权限模式/急停入口/遗留流程。
fn idle_card(
    paths: &SignalPaths,
    states: &[actl_core::state::SessionState],
    now: u64,
) -> Vec<String> {
    let last = match states.last() {
        Some(s) => format!(
            "上次 {} · {} · {}",
            s.command,
            match s.phase {
                actl_core::state::Phase::Done => "完成",
                actl_core::state::Phase::Error => "失败",
                actl_core::state::Phase::Stopped => "停止",
                actl_core::state::Phase::Running => "进行中",
            },
            relative_time(now.saturating_sub(s.ts_ms))
        ),
        None => "暂无活动记录".into(),
    };
    let mut lines = vec![format!("准备开始 · {last}")];
    lines.push(super::ui_text::auto_label(paths.preauthorized()).into());
    lines.push(
        if HOTKEY.load(Ordering::Relaxed) {
            "急停：Ctrl+Alt+F12 或右键菜单"
        } else {
            "急停：右键菜单 → 急停"
        }
        .into(),
    );
    if let Some(id) = super::flow_ui::discover(paths) {
        lines.push(format!("待处理流程 {id}（会话详情可查看）"));
    }
    lines
}

fn relative_time(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}秒前")
    } else if secs < 3600 {
        format!("{} 分钟前", secs / 60)
    } else {
        format!("{}小时前", secs / 3600)
    }
}

unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        super::flow_start::MESSAGE => LRESULT(isize::from(super::flow_start::receive(wp.0 as u32))),
        actl_core::handoff::REQUEST_MESSAGE
        | actl_core::handoff::CHECK_MESSAGE
        | actl_core::handoff::FOREGROUND_MESSAGE => {
            LRESULT(super::handoff::message(msg, wp.0 as u32) as isize)
        }
        actl_core::handoff::RECOVER_MESSAGE => {
            place(hwnd);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            LRESULT(1)
        }
        msg if msg == WM_APP + 44 => {
            menu(hwnd);
            LRESULT(0)
        }
        WM_TIMER => {
            super::handoff::tick();
            tick(hwnd);
            LRESULT(0)
        }
        WM_PAINT => {
            let view = VIEW
                .lock()
                .ok()
                .and_then(|v| v.clone())
                .unwrap_or_else(|| model::view(&[], unix_ms(), None, Some(false)));
            FRAME_READY.store(
                paint::draw(
                    hwnd,
                    &view,
                    HOVER_SLOT.load(Ordering::Relaxed),
                    EXPANDED.load(Ordering::Relaxed),
                ),
                Ordering::Relaxed,
            );
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => {
            let mut pt = POINT {
                x: (lp.0 as u16 as i16) as i32,
                y: ((lp.0 >> 16) as u16 as i16) as i32,
            };
            let _ = ScreenToClient(hwnd, &mut pt);
            let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd);
            // Only the middle text is a drag handle; the stop hit area is never draggable.
            LRESULT(
                if pt.x >= paint::pixels(31, dpi) && pt.x < paint::pixels(181, dpi) {
                    HTCAPTION
                } else {
                    HTCLIENT
                } as isize,
            )
        }
        WM_ENTERSIZEMOVE => {
            DRAG_STOP.store(true, Ordering::Relaxed);
            let control = VIEW
                .lock()
                .ok()
                .and_then(|v| v.as_ref().map(|v| v.control.clone()));
            if let Some(control @ model::Control::Pause { .. }) = control {
                primary(hwnd, control);
            }
            overlay::hide();
            super::perimeter::hide();
            LRESULT(0)
        }
        WM_EXITSIZEMOVE => {
            place(hwnd);
            let mut rc = RECT::default();
            if GetWindowRect(hwnd, &mut rc).is_ok() {
                let _ = std::fs::write(
                    SignalPaths::default().dir.join("signal-pos.txt"),
                    format!("{},{}", rc.left, rc.top),
                );
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = (lp.0 as u16 as i16) as i32;
            let y = ((lp.0 >> 16) as u16 as i16) as i32;
            if let Ok(mut pressed) = PRESSED.lock() {
                *pressed = control_at(hwnd, x, y);
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let x = (lp.0 as u16 as i16) as i32;
            let y = ((lp.0 >> 16) as u16 as i16) as i32;
            let captured = PRESSED.lock().ok().and_then(|mut p| p.take());
            let released = control_at(hwnd, x, y);
            if captured.is_some() || released.is_some() {
                if let Some(control) = captured.filter(|control| Some(control) == released.as_ref())
                {
                    primary(hwnd, control);
                }
                tick(hwnd);
            } else {
                // 点击空白即切换展开/收回(无箭头指示);详情窗口从托盘「会话详情」
                // 或收起态右侧按钮进入。
                set_expanded(hwnd, !EXPANDED.load(Ordering::Relaxed));
            }
            LRESULT(0)
        }
        WM_NCLBUTTONUP => {
            // 拖拽手柄(HTCAPTION)上的"点击未拖拽"同样切换展开;拖拽路径
            // (WM_ENTERSIZEMOVE)不受影响。
            set_expanded(hwnd, !EXPANDED.load(Ordering::Relaxed));
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            menu(hwnd);
            LRESULT(0)
        }
        WM_HOTKEY => {
            if let Err(error) = request_emergency_stop("hotkey") {
                super::popup::show(hwnd, vec!["急停保存失败".into(), error], false);
            }
            tick(hwnd);
            LRESULT(0)
        }
        WM_APP => {
            if (lp.0 as u32 & 0xffff) == WM_RBUTTONUP {
                menu(hwnd);
            } else if (lp.0 as u32 & 0xffff) == WM_LBUTTONUP {
                details(hwnd);
            }
            LRESULT(0)
        }
        super::popup::CHOOSE => {
            menu_action(hwnd, wp.0);
            LRESULT(0)
        }
        CAPTURE_HIDE => {
            super::popup::hide();
            publish_lease(&SignalPaths::default(), "capture");
            if let Ok(mut captures) = CAPTURES.lock() {
                if captures.is_empty() {
                    WAS_VISIBLE.store(IsWindowVisible(hwnd).as_bool(), Ordering::Relaxed);
                }
                captures.push(wp.0 as u32);
            }
            let _ = ShowWindow(hwnd, SW_HIDE);
            overlay::hide();
            super::perimeter::hide();
            LRESULT(1)
        }
        CAPTURE_RESTORE => {
            if let Ok(mut captures) = CAPTURES.lock() {
                if let Some(i) = captures.iter().position(|pid| *pid == wp.0 as u32) {
                    captures.remove(i);
                }
                if captures.is_empty() && WAS_VISIBLE.load(Ordering::Relaxed) {
                    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                }
            }
            LRESULT(0)
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE => {
            place(hwnd);
            LRESULT(0)
        }
        WM_CLOSE | REPLACE_CLOSE => {
            if allow_close(
                &SignalPaths::default(),
                msg,
                actl_uia::display_support::input_busy(),
            ) {
                super::handoff::revoke();
                publish_lease(&SignalPaths::default(), "closed");
                let _ = DestroyWindow(hwnd);
                LRESULT(1)
            } else {
                LRESULT(0)
            }
        }

        WM_DESTROY => {
            super::handoff::revoke();
            super::popup::hide();
            overlay::hide();
            super::perimeter::hide();
            let _ = KillTimer(Some(hwnd), 1);
            let _ = UnregisterHotKey(Some(hwnd), 1);
            let _ = Shell_NotifyIconW(NIM_DELETE, &tray(hwnd));
            if let Ok(mut icon) = TRAY_ICON.lock()
                && let Some((h, _, _)) = icon.take()
            {
                let _ = DestroyIcon(HICON(h as *mut _));
            }
            publish_lease(&SignalPaths::default(), "closed");
            let _ = std::fs::remove_file(SignalPaths::default().dir.join("display-live"));
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

pub unsafe fn run() -> windows::core::Result<()> {
    if std::env::args().any(|a| a == "--menu")
        && !std::env::args().any(|a| a == "--replace")
        && let Ok(existing) = FindWindowW(w!("actl_signal_window"), None)
    {
        PostMessageW(Some(existing), WM_APP + 44, WPARAM(0), LPARAM(0))?;
        return Ok(());
    }
    if std::env::args().any(|a| a == "--replace") {
        if actl_uia::display_support::input_busy() != Some(false) {
            return Err(windows::core::Error::new(
                windows::core::HRESULT(0x80004005u32 as i32),
                "input busy; replacement refused",
            ));
        }
        if let Ok(old) = FindWindowW(w!("actl_signal_window"), None) {
            let mut pid = 0;
            GetWindowThreadProcessId(old, Some(&mut pid));
            let process = windows::Win32::System::Threading::OpenProcess(
                windows::Win32::System::Threading::PROCESS_SYNCHRONIZE,
                false,
                pid,
            )?;
            let mut acknowledged = 0;
            let sent = SendMessageTimeoutW(
                old,
                REPLACE_CLOSE,
                WPARAM(0),
                LPARAM(0),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                2000,
                Some(&mut acknowledged),
            );
            let waited = if sent.0 != 0 && acknowledged == 1 {
                windows::Win32::System::Threading::WaitForSingleObject(process, 4000)
            } else {
                WAIT_FAILED
            };
            let _ = CloseHandle(process);
            if waited != WAIT_OBJECT_0 {
                return Err(windows::core::Error::new(
                    windows::core::HRESULT(0x80004005u32 as i32),
                    "display replacement not acknowledged or exit timed out; old builds require explicit user close (stop state preserved)",
                ));
            }
        }
    }
    struct Instance(HANDLE);
    impl Drop for Instance {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let instance_lock = Instance(windows::Win32::System::Threading::CreateMutexW(
        None,
        false,
        w!("Local\\actl-display-instance"),
    )?);
    if GetLastError() == ERROR_ALREADY_EXISTS {
        return Ok(());
    }
    let _instance_lock = instance_lock;
    let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(
        windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    );
    if FindWindowW(w!("actl_signal_window"), None).is_ok() {
        return Ok(());
    }
    let instance = GetModuleHandleW(None)?;
    let class = w!("actl_signal_window");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(proc),
        hInstance: instance.into(),
        hCursor: LoadCursorW(None, IDC_ARROW)?,
        lpszClassName: class,
        ..Default::default()
    };
    if RegisterClassW(&wc) == 0 {
        return Err(windows::core::Error::from_thread());
    }
    let mut work = RECT::default();
    let _ = SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some((&mut work as *mut RECT).cast()),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );
    let position = std::fs::read_to_string(SignalPaths::default().dir.join("signal-pos.txt"))
        .ok()
        .and_then(|s| {
            let (x, y) = s.split_once(',')?;
            Some((x.parse::<i32>().ok()?, y.parse::<i32>().ok()?))
        });
    let (x, y) = position.unwrap_or((work.right - 320, work.top + 16));
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
        class,
        w!("actl"),
        WS_POPUP,
        x,
        y,
        280,
        34,
        None,
        None,
        Some(instance.into()),
        None,
    )?;
    // actl screenshots use an acknowledged hide; human screen sharing may show the strip.
    place(hwnd);
    if let Ok(mut c) = CURSOR.lock() {
        *c = Some(ActionCursor::new(unix_ms()));
    }
    let mut nid = tray(hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_APP;
    nid.hIcon = update_icon(hwnd, model::Mode::Idle);
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    HOTKEY.store(
        RegisterHotKey(Some(hwnd), 1, MOD_CONTROL | MOD_ALT, VK_F12.0 as u32).is_ok(),
        Ordering::Relaxed,
    );
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    tick(hwnd);
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    SetTimer(Some(hwnd), 1, 100, None);
    if std::env::args().any(|a| a == "--menu") {
        menu(hwnd);
    }
    let _input_watch = super::handoff::watch()?;
    let mut msg = MSG::default();
    loop {
        let result = GetMessageW(&mut msg, None, 0, 0).0;
        if result == -1 {
            return Err(windows::core::Error::from_thread());
        }
        if result == 0 {
            break;
        }
        if !super::popup::dialog_message(&msg) {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn revoke_message_does_not_collide_with_handoff_or_close() {
        for message in [
            actl_core::handoff::REQUEST_MESSAGE,
            actl_core::handoff::CHECK_MESSAGE,
            actl_core::handoff::RECOVER_MESSAGE,
            REPLACE_CLOSE,
            CAPTURE_HIDE,
            CAPTURE_RESTORE,
        ] {
            assert_ne!(crate::flow_start::MESSAGE, message);
        }
    }
    #[test]
    fn replacement_must_not_send_user_close() {
        let source = include_str!("shell.rs");
        let replacement = source.split("pub unsafe fn run()").nth(1).unwrap();
        let replacement = replacement.split("struct Instance").next().unwrap();
        assert!(
            !replacement.contains("PostMessageW(Some(old), WM_CLOSE"),
            "replacement must not take the user-close path that sets emergency stop"
        );
    }
    #[test]
    fn ordinary_close_does_not_create_stop_and_preserves_existing_stop() {
        let dir = std::env::temp_dir().join(actl_core::snapshot::new_snapshot_id());
        let paths = SignalPaths::at(dir.clone());
        assert!(allow_close(&paths, REPLACE_CLOSE, Some(false)));
        assert!(!paths.stop_requested());
        assert!(!allow_close(&paths, REPLACE_CLOSE, Some(true)));
        assert!(!allow_close(&paths, REPLACE_CLOSE, None));
        assert!(!paths.stop_requested());
        assert!(allow_close(&paths, WM_CLOSE, Some(true)));
        assert!(
            !paths.stop_requested(),
            "ordinary close must not create sticky emergency stop"
        );
        paths.request_stop().unwrap();
        let original = std::fs::read(paths.stop_file()).unwrap();
        assert!(allow_close(&paths, REPLACE_CLOSE, Some(false)));
        assert_eq!(std::fs::read(paths.stop_file()).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn empty_stop_file_still_means_stop_requested() {
        let dir = std::env::temp_dir().join(format!(
            "actl-stop-{}",
            actl_core::snapshot::new_snapshot_id()
        ));
        let paths = SignalPaths::at(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(paths.stop_file(), "").unwrap();
        let observed = stop_timestamp(&paths);
        let _ = std::fs::remove_dir_all(dir);
        assert!(observed.is_some());
    }
}
