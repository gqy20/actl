//! Visible, non-activating consent panel and passive input observation.
use actl_core::{
    handoff::*,
    state::{SignalPaths, unix_ms},
};
use std::{
    cell::RefCell,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::{Win32::Foundation::*, Win32::System::LibraryLoader::GetModuleHandleW, core::w};

thread_local! {
    static PANEL_REQUEST: RefCell<Option<Request>> = const { RefCell::new(None) };
    static PANEL_VIEW: RefCell<Option<super::panel_render::PanelView>> = const { RefCell::new(None) };
    static PANEL_HOVER: std::cell::Cell<Option<super::panel_render::Hit>> = const { std::cell::Cell::new(None) };
    static PANEL_PRESSED: std::cell::Cell<Option<super::panel_render::Hit>> = const { std::cell::Cell::new(None) };
}
static WATCH_RUNNING: AtomicBool = AtomicBool::new(false);

/// 强制展开态(ACTL_HANDOFF_FORCE_EXPANDED=1):force panel 的姊妹调试开关——
/// 面板初始即展开上下文层,供展开态文案/布局的截图验收。纯视觉,无安全面。
fn force_expanded() -> bool {
    std::env::var("ACTL_HANDOFF_FORCE_EXPANDED").as_deref() == Ok("1")
}

/// 面板居中原点:主屏工作区内水平居中、垂直 1/3 偏上(视觉重心,避开
/// 顶部的横条与系统通知区)。出卡是"需要你决策"的 UI——显眼优先于
/// 不打扰;NOACTIVATE 不抢焦点的既有语义不变。纯函数,单测钉住。
/// 从窗口标题提取应用名:Windows 惯例 "文档名 - 应用名"——"无标题 -
/// Notepad" 里"无标题"是未保存文档的默认名,对授权决策无意义,只取
/// 最后一段应用名。无分隔符的标题(FlClash/ZCode 等标题即应用名)原样。
/// 纯函数,单测钉住。
fn app_name_from_title(title: &str) -> &str {
    match title.rsplit_once(" - ") {
        Some((_, app)) if !app.trim().is_empty() => app.trim(),
        _ => title.trim(),
    }
}

fn centered_origin(work: &RECT, width_px: i32, height_px: i32) -> (i32, i32) {
    let x = work.left + ((work.right - work.left) - width_px) / 2;
    let y = work.top + ((work.bottom - work.top) - height_px) / 3;
    (x.max(work.left + 8), y.max(work.top + 8))
}

/// 强制出卡开关(ACTL_HANDOFF_FORCE_PANEL=1):跳过信任集/预授权自动短路,
/// 逐请求弹卡等人。方向收紧的调试/验收通道(见 message() 内注释)。
fn force_panel() -> bool {
    std::env::var("ACTL_HANDOFF_FORCE_PANEL").as_deref() == Ok("1")
}
static INPUT_SEQ: AtomicU64 = AtomicU64::new(0);

fn audit(request: &Request, stage: &str, reason: &str) {
    super::handoff_audit::record(
        request,
        stage,
        reason,
        INPUT_SEQ.load(Ordering::SeqCst),
        super::input_watch::ACTIVITY.load(Ordering::SeqCst),
    );
}
fn activity() -> u64 {
    INPUT_SEQ
        .load(Ordering::SeqCst)
        .wrapping_add(super::input_watch::ACTIVITY.load(Ordering::SeqCst))
}

/// 交接授权快捷键:Ctrl+Alt+Y(=开始/继续;Ctrl+Alt+F12 已留作急停)。
/// 与按钮等价的授权通道——免鼠标行程与落点瞄准;授权动作的余韵(键抬起/
/// 手部后摇)由 Consent 宽限窗(GRACE_MS)统一吸收。
const HOTKEY_ID: i32 = 0xB01;
const HOTKEY_KEY: u32 = 'Y' as u32;
#[derive(Default)]
struct Service {
    generation: Option<String>,
    consent: Consent,
    request: Option<(u32, Request)>,
    deferred: Option<String>,
    active: Option<(u32, String, String)>,
    active_request: Option<Request>,
    audited_failure: Option<String>,
    panel: Option<HWND>,
    failed_call: Option<String>,
    paused_call: Option<String>,
    foreground_call: Option<String>,
    pardon: super::pardon::State,
}
thread_local! { static SERVICE: RefCell<Service> = RefCell::new(Service::default()); }

impl Service {
    fn audit_failure(&mut self, request: Option<&Request>, reason: &str) {
        let request = request.or(self.active_request.as_ref());
        if let Some(request) = request
            && self.audited_failure.as_deref() != Some(&request.call)
        {
            audit(request, "revoked", reason);
            self.audited_failure = Some(request.call.clone());
        }
    }
    fn invalidate(&mut self) {
        self.consent.revoke();
        self.active = None;
        self.active_request = None;
        self.request = None;
        self.generation = None;
        self.foreground_call = None;
        unsafe {
            close_panel(self);
        }
    }
    fn observe_generation(&mut self, generation: &str) {
        if self.generation.as_deref() != Some(generation) {
            self.invalidate();
            self.generation = Some(generation.into());
        }
    }
}

struct Hooks(HHOOK, HHOOK);
impl Drop for Hooks {
    fn drop(&mut self) {
        unsafe {
            let _ = UnhookWindowsHookEx(self.0);
            let _ = UnhookWindowsHookEx(self.1);
        }
    }
}
unsafe fn install_hooks() -> windows::core::Result<Hooks> {
    let module = GetModuleHandleW(None)?;
    let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard), Some(module.into()), 0)?;
    match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse), Some(module.into()), 0) {
        Ok(mouse) => Ok(Hooks(keyboard, mouse)),
        Err(e) => {
            let _ = UnhookWindowsHookEx(keyboard);
            Err(e)
        }
    }
}
// Keep callbacks off the renderer thread: slow paint/IO must not starve hooks.
pub struct Watch(u32, Option<std::thread::JoinHandle<()>>);
impl Drop for Watch {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.0, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(thread) = self.1.take() {
            let _ = thread.join();
        }
    }
}
pub unsafe fn watch() -> windows::core::Result<Watch> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let thread = std::thread::Builder::new()
        .name("actl-input-watch".into())
        .spawn(move || unsafe {
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            let hooks = match install_hooks() {
                Ok(hooks) => hooks,
                Err(error) => {
                    let _ = tx.send(Err(error));
                    return;
                }
            };
            let _hooks = hooks;
            let _raw = match super::input_watch::RawWatch::start() {
                Ok(raw) => raw,
                Err(error) => {
                    let _ = tx.send(Err(error));
                    return;
                }
            };
            struct Running;
            impl Drop for Running {
                fn drop(&mut self) {
                    WATCH_RUNNING.store(false, Ordering::SeqCst);
                }
            }
            WATCH_RUNNING.store(true, Ordering::SeqCst);
            let _running = Running;
            let id = windows::Win32::System::Threading::GetCurrentThreadId();
            if tx.send(Ok(id)).is_err() {
                return;
            }
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        })
        .map_err(|e| {
            windows::core::Error::new(windows::core::HRESULT(0x80004005u32 as i32), e.to_string())
        })?;
    match rx.recv() {
        Ok(Ok(id)) => Ok(Watch(id, Some(thread))),
        Ok(Err(error)) => {
            let _ = thread.join();
            Err(error)
        }
        Err(_) => {
            let _ = thread.join();
            Err(windows::core::Error::new(
                windows::core::HRESULT(0x80004005u32 as i32),
                "input watcher failed",
            ))
        }
    }
}
unsafe extern "system" fn keyboard(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let event = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        super::input_diagnostics::hook(event.flags.contains(LLKHF_INJECTED), event.dwExtraInfo);
        if external_input(event.flags.contains(LLKHF_INJECTED), event.dwExtraInfo) {
            INPUT_SEQ.fetch_add(1, Ordering::SeqCst);
            super::pardon::note_input(true);
        }
    }
    CallNextHookEx(None, code, wp, lp)
}
unsafe extern "system" fn mouse(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let event = &*(lp.0 as *const MSLLHOOKSTRUCT);
        super::input_diagnostics::hook(event.flags & LLMHF_INJECTED != 0, event.dwExtraInfo);
        if external_input(event.flags & LLMHF_INJECTED != 0, event.dwExtraInfo) {
            INPUT_SEQ.fetch_add(1, Ordering::SeqCst);
            // 误触赦免只认纯鼠标移动；任何按键、点击或滚轮都是硬输入。
            super::pardon::note_input(wp.0 != WM_MOUSEMOVE as usize);
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

/// CHECK 让行的响应裁决(显示协议 v11,批次3):Standing 授权下输入只是活跃
/// → YIELD_BUSY,客户端有界等待安静而非立即失败;授权真被撤销/过期 → YIELDED。
fn check_response(reason: &str) -> usize {
    if reason == "input_active" {
        actl_core::handoff::YIELD_BUSY
    } else {
        YIELDED
    }
}

fn read_request(paths: &SignalPaths, pid: u32) -> Option<Request> {
    let data = std::fs::read(paths.dir.join(format!("handoff-{pid}.json"))).ok()?;
    if data.len() > 8192 {
        return None;
    }
    let r: Request = serde_json::from_slice(&data).ok()?;
    r.fresh(unix_ms()).then_some(r)
}

/// Synchronous query: callback input counters are checked at every injection boundary.
pub fn message(msg: u32, pid: u32) -> usize {
    if !WATCH_RUNNING.load(Ordering::SeqCst) || !super::input_watch::healthy() {
        SERVICE.with(|s| {
            let mut s = s.borrow_mut();
            s.consent.revoke_with_reason("input_monitor_unavailable");
            s.audit_failure(
                read_request(&SignalPaths::default(), pid).as_ref(),
                "input_monitor_unavailable",
            );
        });
        return MONITOR_UNAVAILABLE;
    }
    SERVICE.with(|cell| {
        let mut s = cell.borrow_mut();
        let paths = SignalPaths::default();
        let Ok(generation) = paths.execution_generation() else {
            s.invalidate();
            return CANCELLED;
        };
        s.observe_generation(&generation);
        let seq = activity();
        if msg == CHECK_MESSAGE || msg == FOREGROUND_MESSAGE {
            if paths.stop_requested() {
                s.consent.revoke();
                return CANCELLED;
            }
            let Some((owner, call, task)) = s.active.clone() else {
                return YIELDED;
            };
            if owner == pid && s.paused_call.as_deref() == Some(&call) {
                return USER_PAUSED;
            }
            if owner == pid
                && let Some(request) = s.active_request.as_ref()
                && request.task.starts_with("rt-window-")
            {
                if !super::controls::realtime_window_request(&paths, request, pid) {
                    return CANCELLED;
                }
                if super::pardon::last_input()
                    .is_some_and(|last| unix_ms().saturating_sub(last) < 300)
                {
                    return actl_core::handoff::YIELD_BUSY;
                }
            }
            return if owner == pid && s.consent.check(&task, seq, unix_ms()) {
                if msg == FOREGROUND_MESSAGE
                    && let Some(mut request) = s.active_request.clone()
                {
                    request.ts_ms = unix_ms();
                    super::foreground::transfer(pid, &request);
                }
                ALLOWED
            } else {
                let reason = s.consent.reason();
                let response = check_response(reason);
                if response != actl_core::handoff::YIELD_BUSY {
                    // BUSY 不落审计:客户端 150ms 轮询会刷屏;终态让行才记一次。
                    s.audit_failure(None, reason);
                }
                response
            };
        }
        let Some(r) = read_request(&paths, pid) else {
            return YIELDED;
        };
        if r.generation != generation {
            return CANCELLED;
        }
        if s.paused_call.as_deref() == Some(&r.call) {
            return USER_PAUSED;
        }
        if s.failed_call.as_deref() == Some(&r.call) {
            return PANEL_UNAVAILABLE;
        }
        if s.deferred.as_deref() == Some(&r.call) {
            return DEFERRED;
        }
        let realtime_window = r.task.starts_with("rt-window-");
        if realtime_window && !super::controls::realtime_window_request(&paths, &r, pid) {
            return CANCELLED;
        }
        // 强制出卡(ACTL_HANDOFF_FORCE_PANEL=1,调试/验收通道):跳过指纹
        // 信任与全局预授权两个**自动**短路,落到挂起出卡等人。方向收紧——
        // 只会增加人工确认,永不减少;agent 可设(它无法借此获得授权,只会
        // 让自己多等宽限期)。显示端进程级开关:随 display-start 的环境
        // 注入,生命周期=显示端进程,重启(不带 env)即恢复默认。
        if force_panel() {
            audit(&r, "pending", "force_panel");
        } else {
            if realtime_window {
                s.consent
                    .allow_with_policy(&r.task, seq, unix_ms(), Approval::Standing);
                super::foreground::transfer(pid, &r);
                s.foreground_call = Some(r.call.clone());
                audit(&r, "granted", "realtime_window_session");
                s.active_request = Some(r.clone());
                s.active = Some((pid, r.call, r.task));
                return ALLOWED;
            }
            // 始终信任此流程(指纹持久信任,与全局预授权正交):请求带计划指纹
            // 且指纹在信任集内 → 与预授权同路径即刻 Standing 授予。模板变更 →
            // 指纹变 → 信任集不匹配 → 重新走出卡确认(用户点一次即再入信任集)。
            if !paths.stop_requested()
                && let Some(hash) = r.plan_hash.as_deref()
                && paths.trust_store().trusted(hash)
            {
                s.consent
                    .allow_with_policy(&r.task, seq, unix_ms(), Approval::Standing);
                if s.foreground_call.as_deref() != Some(&r.call) {
                    super::foreground::transfer(pid, &r);
                    s.foreground_call = Some(r.call.clone());
                }
                audit(&r, "granted", "flow_trusted");
                s.active_request = Some(r.clone());
                s.active = Some((pid, r.call, r.task));
                return ALLOWED;
            }
            // 预授权模式(用户在托盘开启的常驻信任):请求即刻按 Standing 授予,
            // 不出卡、不点击。急停/监听健康/代次检查已在上方完成;用户输入仍会
            // 让行(Standing 的 check 对输入变化只拒绝不撤销,安静后自动通过)。
            if !paths.stop_requested() && paths.preauthorized() {
                s.consent
                    .allow_with_policy(&r.task, seq, unix_ms(), Approval::Standing);
                if s.foreground_call.as_deref() != Some(&r.call) {
                    super::foreground::transfer(pid, &r);
                    s.foreground_call = Some(r.call.clone());
                }
                audit(&r, "granted", "preauthorized");
                s.active_request = Some(r.clone());
                s.active = Some((pid, r.call, r.task));
                return ALLOWED;
            }
        } // force_panel 时跳过的自动短路区结束
        // check_policy 复用**既有授权**(真的授权过)不受 force panel 影响。
        if !paths.stop_requested() && s.consent.check_policy(&r.task, seq, unix_ms(), r.approval) {
            if s.foreground_call.as_deref() != Some(&r.call) {
                super::foreground::transfer(pid, &r);
                s.foreground_call = Some(r.call.clone());
            }
            audit(&r, "reused", "allowed");
            s.active_request = Some(r.clone());
            s.active = Some((pid, r.call, r.task));
            return ALLOWED;
        }
        // A different caller cannot overwrite a visible prompt.
        if s.request
            .as_ref()
            .is_none_or(|(_, pending)| pending.call == r.call)
        {
            s.request = Some((pid, r));
        }
        PENDING
    })
}

unsafe fn close_panel(s: &mut Service) {
    if let Some(hwnd) = s.panel.take() {
        let _ = DestroyWindow(hwnd);
    }
}
pub unsafe fn tick() {
    tick_with(&SignalPaths::default(), super::input_watch::healthy());
}
unsafe fn tick_with(paths: &SignalPaths, healthy: bool) {
    SERVICE.with(|cell| {
        let mut s = cell.borrow_mut();
        // The caller may have exited or stopped polling. Retire its visible prompt
        // independently, including repairs that leave no stop-requested marker.
        let Ok(generation) = paths.execution_generation() else {
            s.invalidate();
            return;
        };
        s.observe_generation(&generation);
        if paths.stop_requested() || !healthy {
            s.consent.revoke_with_reason(if healthy {
                "stopped"
            } else {
                "input_monitor_unavailable"
            });
            let reason = s.consent.reason();
            s.audit_failure(None, reason);
        }
        if let Some((pid, request)) = &s.request
            && read_request(paths, *pid).is_none_or(|r| r.call != request.call)
        {
            s.request = None;
            close_panel(&mut s);
        }
        if s.request.is_some() && s.panel.is_none() {
            match create_panel(s.request.as_ref().map(|(_, r)| r)) {
                Ok(hwnd) => {
                    if let Some((_, request)) = &s.request {
                        audit(request, "shown", s.consent.reason());
                    }
                    s.pardon.on_card();
                    s.panel = Some(hwnd);
                }
                Err(e) => {
                    eprintln!("NOT_ACTIONABLE: handoff panel unavailable: {e}");
                    s.failed_call = s.request.take().map(|(_, r)| r.call);
                }
            }
        }
        // force panel 开启时误触赦免同样跳过(与 message() 的自动短路同方向):
        // 出卡等人 = 演示/验收的"逐次确认"形态,pardoner 不得替人点卡。
        if s.request.is_some()
            && s.panel.is_some()
            && !force_panel()
            && let Some((pid, request)) = s.request.clone()
            && super::pardon::consider_card(&mut s.pardon, paths, &request, |expected| {
                expected != 0 && (unsafe { GetForegroundWindow() }.0 as isize) == expected
            })
        {
            // 误触自动恢复：条件与 decide(start=true) 相同，仅授权来源不同。
            let fresh = read_request(paths, pid).is_some_and(|now| now.call == request.call);
            if fresh
                && WATCH_RUNNING.load(Ordering::SeqCst)
                && super::input_watch::healthy()
                && paths.acknowledge_stop(&request.generation).is_ok()
            {
                s.consent
                    .allow_with_policy(&request.task, activity(), unix_ms(), request.approval);
                audit(&request, "granted", "input_pardoned");
                super::foreground::transfer(pid, &request);
                s.foreground_call = Some(request.call.clone());
                s.active_request = Some(request.clone());
                s.active = Some((pid, request.call.clone(), request.task.clone()));
                super::pardon::mark_pardoned(&mut s.pardon);
                s.request = None;
                close_panel(&mut s);
            }
        }
        if s.request.is_none() && s.panel.is_none() && !force_panel() {
            super::pardon::consider_flow_resume(&mut s.pardon, paths, &generation);
        }
    });
}

unsafe fn create_panel(request: Option<&Request>) -> windows::core::Result<HWND> {
    let hwnd = build_panel(request)?;
    // DWM 现代窗口质感(2026-11-21 用户反馈"面板与横条质感差别很大"):
    // 面板是 WS_POPUP 无边框窗口,拿不到 Win11 给常规窗口的默认圆角/
    // 边框——显式声明。横条是 D2D 自绘圆角浮层,面板圆角对齐其外形;
    // 边框色用面板主题描边(幽灵描边同款),不是系统默认灰。
    use windows::Win32::Graphics::Dwm::{
        DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_ROUND, DwmSetWindowAttribute,
    };
    let corner = DWM_WINDOW_CORNER_PREFERENCE(DWMWCP_ROUND.0);
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
        std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
    );
    let border = COLORREF(0x4A4F55);
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_BORDER_COLOR,
        (&border as *const COLORREF).cast(),
        std::mem::size_of::<COLORREF>() as u32,
    );
    if RegisterHotKey(Some(hwnd), HOTKEY_ID, MOD_CONTROL | MOD_ALT, HOTKEY_KEY).is_err()
        && let Ok(label) = GetDlgItem(Some(hwnd), 105)
    {
        let _ = SetWindowTextW(label, w!("请点击按钮确认"));
    }
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    Ok(hwnd)
}
pub(super) unsafe fn build_panel(request: Option<&Request>) -> windows::core::Result<HWND> {
    build_panel_with(request, &SignalPaths::default())
}
pub(super) unsafe fn build_panel_with(
    request: Option<&Request>,
    paths: &SignalPaths,
) -> windows::core::Result<HWND> {
    let module = GetModuleHandleW(None)?;
    let class = w!("actl_handoff_window");
    let wc = WNDCLASSW {
        lpfnWndProc: Some(panel_proc),
        hInstance: module.into(),
        hCursor: LoadCursorW(None, IDC_ARROW)?,
        style: CS_DROPSHADOW,
        hbrBackground: HBRUSH::default(),
        lpszClassName: class,
        ..Default::default()
    };
    RegisterClassW(&wc);
    let plan = request.and_then(|r| super::ui_text::plan(paths, &r.task));
    // 文案组装(范式调研见 docs/06 §7.5.5):问句主线/权限清单/风险行/
    // 具体响应按钮;技术细节(任务编号/目标原文/让行说明)收进展开层。
    let identity = plan.map(|p| format!("任务：{}", super::ui_text::task_title(Some(&p))));
    let target_title = request
        .map(|r| app_name_from_title(r.target.as_str()))
        .filter(|t| !t.is_empty())
        .unwrap_or("目标窗口");
    let view = super::panel_render::PanelView {
        identity,
        items: vec![
            "代你操作键鼠与剪贴板".into(),
            format!("切换到 {target_title} 窗口"),
        ],
        warn: request
            .is_some_and(|r| actl_core::decision::dangerous(None, Some(r.target.as_str()))),
        grant_label: if request.is_some_and(|r| r.approval == Approval::OncePerRun) {
            "本任务总是允许".into()
        } else {
            "允许".into()
        },
        decline_label: "拒绝".into(),
        context_lines: request
            .map(|r| {
                let mut lines = Vec::new();
                // 无任务编号的单命令不显示空值行(2026-11-21 展开态反馈)
                if !r.task.is_empty() {
                    lines.push(format!("任务编号：{}", r.task));
                }
                lines.push(format!("目标：{}", r.target));
                lines.push("确认后你一动键鼠，它就会停下".into());
                lines
            })
            .unwrap_or_default(),
        expanded: force_expanded(),
    };
    let metrics = super::panel_render::metrics(&view);
    let mut work = RECT::default();
    SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some((&mut work as *mut RECT).cast()),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    )?;
    let (init_x, init_y) = centered_origin(
        &work,
        super::panel_render::WIDTH as i32,
        metrics.height as i32,
    );
    // WS_EX_LAYERED:内容由 D2D 渲染器经 UpdateLayeredWindow 呈现(横条同款
    // 管线),不再使用 GDI 子控件——渲染代差的根因修复(2026-11-21)。
    let hwnd = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
        class,
        w!("actl · 等待交接"),
        WS_POPUP,
        init_x,
        init_y,
        10,
        10,
        None,
        None,
        Some(module.into()),
        None,
    )?;
    PANEL_REQUEST.with(|r| *r.borrow_mut() = request.cloned());
    PANEL_VIEW.with(|v| *v.borrow_mut() = Some(view));
    // DWM 圆角与主题边框:WS_POPUP 无边框窗口显式声明 Win11 质感。
    use windows::Win32::Graphics::Dwm::{
        DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE,
        DWMWCP_ROUND, DwmSetWindowAttribute,
    };
    let corner = DWM_WINDOW_CORNER_PREFERENCE(DWMWCP_ROUND.0);
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_WINDOW_CORNER_PREFERENCE,
        (&corner as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
        std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
    );
    let border = COLORREF(0x4A4F55);
    let _ = DwmSetWindowAttribute(
        hwnd,
        DWMWA_BORDER_COLOR,
        (&border as *const COLORREF).cast(),
        std::mem::size_of::<COLORREF>() as u32,
    );
    if RegisterHotKey(Some(hwnd), HOTKEY_ID, MOD_CONTROL | MOD_ALT, HOTKEY_KEY).is_err()
        && let Ok(label) = GetDlgItem(Some(hwnd), 105)
    {
        let _ = SetWindowTextW(label, w!("请点击按钮确认"));
    }
    let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    present_panel(hwnd);
    Ok(hwnd)
}

/// 按当前 PanelView 重绘面板(ULW 呈现)。状态变化(展开切换/hover)的
/// 唯一重绘入口;ULW 的 size 参数同时收正窗口尺寸。
unsafe fn present_panel(hwnd: HWND) {
    let dpi = GetDpiForWindow(hwnd);
    PANEL_VIEW.with(|cell| {
        if let Some(view) = cell.borrow().as_ref() {
            let metrics = super::panel_render::metrics(view);
            let width_px = super::paint::pixels(super::panel_render::WIDTH as i32, dpi);
            let height_px = super::paint::pixels(metrics.height as i32, dpi);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                width_px,
                height_px,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            super::panel_render::present_panel(
                hwnd,
                view,
                PANEL_HOVER.with(|h| h.get()),
                PANEL_PRESSED.with(|p| p.get()),
                dpi,
            );
        }
    });
}

/// 居中重设(尺寸变化后调用):保持面板在主屏工作区居中。
unsafe fn recenter_panel(hwnd: HWND) {
    let mut work = RECT::default();
    let _ = SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some((&mut work as *mut RECT).cast()),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );
    let mut rect = RECT::default();
    let _ = GetWindowRect(hwnd, &mut rect);
    let (x, y) = centered_origin(&work, rect.right - rect.left, rect.bottom - rect.top);
    let _ = SetWindowPos(
        hwnd,
        None,
        x,
        y,
        0,
        0,
        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
    );
}

/// 鼠标客户区坐标(物理像素)→ DIP。
unsafe fn client_dip(hwnd: HWND, lp: LPARAM) -> (f32, f32) {
    let dpi = GetDpiForWindow(hwnd).max(96) as f32;
    let x = (lp.0 & 0xffff) as u16 as f32 * 96.0 / dpi;
    let y = ((lp.0 >> 16) & 0xffff) as i16 as f32 * 96.0 / dpi;
    (x, y)
}

unsafe fn panel_hit_at(hwnd: HWND, lp: LPARAM) -> Option<super::panel_render::Hit> {
    PANEL_VIEW.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|view| {
                let layout = super::panel_render::metrics(view);
                let (x, y) = client_dip(hwnd, lp);
                super::panel_render::hit_test(&layout, x, y)
            })
            .unwrap_or(None)
    })
}

unsafe fn redraw_panel(hwnd: HWND) {
    let dpi = GetDpiForWindow(hwnd);
    PANEL_VIEW.with(|cell| {
        if let Some(view) = cell.borrow().as_ref() {
            super::panel_render::present_panel(
                hwnd,
                view,
                PANEL_HOVER.with(|h| h.get()),
                PANEL_PRESSED.with(|p| p.get()),
                dpi,
            );
        }
    });
}

/// 鼠标进出面板的 hover 跟踪(TrackMouseEvent 需要显式登记离开事件)。
unsafe fn track_mouse(hwnd: HWND) {
    let mut track = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        ..Default::default()
    };
    let _ = TrackMouseEvent(&mut track);
}

unsafe extern "system" fn panel_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN => {
            SetCapture(hwnd);
            let hit = panel_hit_at(hwnd, lp);
            PANEL_PRESSED.with(|p| p.set(hit));
            redraw_panel(hwnd);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            let pressed = PANEL_PRESSED.with(|p| p.take());
            redraw_panel(hwnd);
            let released = panel_hit_at(hwnd, lp);
            if let Some(hit) = pressed
                && released == Some(hit)
            {
                dispatch_hit(hwnd, hit);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let hit = panel_hit_at(hwnd, lp);
            let changed = PANEL_HOVER.with(|h| {
                let prev = h.get();
                if prev != hit {
                    h.set(hit);
                    true
                } else {
                    false
                }
            });
            if changed {
                track_mouse(hwnd);
                redraw_panel(hwnd);
            }
            LRESULT(0)
        }
        m if m == WM_MOUSELEAVE => {
            PANEL_HOVER.with(|h| h.set(None));
            PANEL_PRESSED.with(|p| p.set(None));
            redraw_panel(hwnd);
            LRESULT(0)
        }
        WM_HOTKEY if wp.0 as i32 == HOTKEY_ID => {
            decide(hwnd, true);
            LRESULT(0)
        }
        WM_CLOSE => {
            decide(hwnd, false);
            LRESULT(0)
        }
        WM_DPICHANGED => {
            present_panel(hwnd);
            recenter_panel(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_ID);
            PANEL_REQUEST.with(|r| r.borrow_mut().take());
            PANEL_VIEW.with(|v| v.borrow_mut().take());
            PANEL_HOVER.with(|h| h.set(None));
            PANEL_PRESSED.with(|p| p.set(None));
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// 命中分派:动作语义与迁移前的按钮 id 一致——允许=decide(true),
/// 拒绝/关闭=decide(false),详情=切换展开态并重绘。
unsafe fn dispatch_hit(hwnd: HWND, hit: super::panel_render::Hit) {
    match hit {
        super::panel_render::Hit::Grant => decide(hwnd, true),
        super::panel_render::Hit::Decline | super::panel_render::Hit::Close => decide(hwnd, false),
        super::panel_render::Hit::Details => {
            PANEL_VIEW.with(|cell| {
                if let Some(view) = cell.borrow_mut().as_mut() {
                    view.expanded = !view.expanded;
                }
            });
            present_panel(hwnd);
            recenter_panel(hwnd);
        }
    }
}

/// 授权/稍后的共同裁决:开始(按钮或 Ctrl+Alt+Y)在请求仍新鲜且未停止时
/// 授予 Consent;其余路径(关闭/稍后/过期)记 deferred。任何路径都收面板。
unsafe fn decide(_hwnd: HWND, start: bool) {
    // No outstanding SERVICE borrow when dispatching user messages.
    SERVICE.with(|cell| {
        let mut s = cell.borrow_mut();
        if let Some((pid, r)) = s.request.take() {
            let fresh =
                read_request(&SignalPaths::default(), pid).is_some_and(|now| now.call == r.call);
            if start
                && fresh
                && WATCH_RUNNING.load(Ordering::SeqCst)
                && super::input_watch::healthy()
                && SignalPaths::default()
                    .acknowledge_stop(&r.generation)
                    .is_ok()
            {
                s.consent
                    .allow_with_policy(&r.task, activity(), unix_ms(), r.approval);
                audit(&r, "granted", "user_start");
                // 始终信任此流程:用户确认了带指纹的 standing 请求 → 指纹入信任集。
                // 语义 = "这份计划(模板)我信任,后续同模板免点击";模板改了(指纹变)
                // 下次首跑会再出一次卡。显示端 UI 独占写入。
                if let Some(hash) = r.plan_hash.as_deref() {
                    let paths = SignalPaths::default();
                    let mut store = paths.trust_store();
                    store.grant(hash, &r.task, unix_ms());
                    paths.save_trust_store(&store);
                    actl_core::signal_session::handoff_event("flow_trust_granted");
                }
                super::foreground::transfer(pid, &r);
                s.foreground_call = Some(r.call.clone());
            } else {
                s.deferred = Some(r.call);
            }
        }
        close_panel(&mut s);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn check_response_distinguishes_busy_standby_from_revoked_yield() {
        // Standing 输入活跃 → BUSY(客户端等待);撤销/过期/任务变更 → 维持 YIELDED。
        assert_eq!(
            check_response("input_active"),
            actl_core::handoff::YIELD_BUSY
        );
        for revoked in [
            "revoked",
            "external_input",
            "duration_expired",
            "different_task",
        ] {
            assert_eq!(check_response(revoked), YIELDED);
        }
    }
    #[test]
    fn panel_metrics_shrink_and_grow_with_conditional_blocks() {
        let bare = crate::panel_render::PanelView {
            identity: None,
            items: vec!["▪ a".into(), "▪ b".into()],
            warn: false,
            grant_label: "允许".into(),
            decline_label: "拒绝".into(),
            context_lines: vec![],
            expanded: false,
        };
        let m = crate::panel_render::metrics(&bare);
        assert_eq!(m.height, 158.0, "bare view is the minimal skeleton");

        let with_identity = crate::panel_render::PanelView {
            identity: Some("任务：word-edit".into()),
            ..bare.clone()
        };
        assert!(
            crate::panel_render::metrics(&with_identity).height > m.height,
            "identity block takes room"
        );

        let risky = crate::panel_render::PanelView {
            warn: true,
            ..bare.clone()
        };
        assert!(
            crate::panel_render::metrics(&risky).height > m.height,
            "the amber risk row takes room"
        );

        let expanded = crate::panel_render::PanelView {
            expanded: true,
            context_lines: vec!["任务编号：x".into()],
            ..bare.clone()
        };
        assert!(
            crate::panel_render::metrics(&expanded).height > m.height,
            "the expanded context block takes room"
        );
    }

    #[test]
    fn panel_hit_test_is_exact_per_button() {
        let bare = crate::panel_render::PanelView {
            identity: None,
            items: vec!["▪ a".into(), "▪ b".into()],
            warn: false,
            grant_label: "允许".into(),
            decline_label: "拒绝".into(),
            context_lines: vec![],
            expanded: false,
        };
        let m = crate::panel_render::metrics(&bare);
        let (gx, gy, gw, gh) = m.grant;
        let center = (gx + gw / 2.0, gy + gh / 2.0);
        assert_eq!(
            crate::panel_render::hit_test(&m, center.0, center.1),
            Some(crate::panel_render::Hit::Grant)
        );
        let (dx, dy, dw, dh) = m.details;
        assert_eq!(
            crate::panel_render::hit_test(&m, dx + dw / 2.0, dy + dh / 2.0),
            Some(crate::panel_render::Hit::Details)
        );
        // 按钮之间是空白——不命中(无"就近吸附")
        let gap_x = (dx + dw + m.decline.0) / 2.0;
        assert_eq!(
            crate::panel_render::hit_test(&m, gap_x, gy + gh / 2.0),
            None,
            "the gap between buttons is not a button"
        );
    }
}

/// Target only the invocation represented by the clicked strip, never a global stop.
pub fn pause_call(call: &str) {
    SERVICE.with(|cell| {
        let mut s = cell.borrow_mut();
        let owns = s.active.as_ref().is_some_and(|(_, c, _)| c == call)
            || s.request.as_ref().is_some_and(|(_, r)| r.call == call);
        if owns {
            s.consent.revoke();
        }
        s.paused_call = Some(call.into());
        if s.request.as_ref().is_some_and(|(_, r)| r.call == call) {
            s.request = None;
            unsafe {
                close_panel(&mut s);
            }
        }
    });
}
/// A real user's Continue click grants only the flow that the button is bound to.
pub fn allow_flow(task: &str, generation: &str) -> bool {
    if !WATCH_RUNNING.load(Ordering::SeqCst) || !super::input_watch::healthy() {
        return false;
    }
    let paths = SignalPaths::default();
    let Some(plan) = super::ui_text::plan(&paths, task) else {
        return false;
    };
    let policy = match plan.get("handoff") {
        None | Some(serde_json::Value::Null) => Policy::default(),
        Some(value) => match serde_json::from_value::<Policy>(value.clone()) {
            Ok(policy) => policy,
            Err(_) => return false,
        },
    };
    if paths.acknowledge_stop(generation).is_err() {
        return false;
    }
    SERVICE.with(|cell| {
        let mut s = cell.borrow_mut();
        s.observe_generation(generation);
        s.consent
            .allow_with_policy(task, activity(), unix_ms(), policy.approval);
    });
    true
}
pub fn revoke() {
    SERVICE.with(|cell| cell.borrow_mut().consent.revoke());
}

#[cfg(test)]
#[path = "handoff_lifecycle_tests.rs"]
mod lifecycle_tests;

#[cfg(test)]
mod pause_tests {
    use super::*;
    #[test]
    fn changing_generation_revokes_same_task_grant_and_active_caller() {
        let mut s = Service::default();
        s.observe_generation("old");
        s.consent.allow("task", 0, 100);
        s.active = Some((42, "call".into(), "task".into()));
        s.observe_generation("new");
        assert!(s.active.is_none());
        assert!(!s.consent.check("task", 0, 101));
        s.consent.allow("task", 0, 102);
        s.observe_generation("new");
        assert!(s.consent.check("task", 0, 103));
    }
    #[test]
    fn revoke_requires_new_consent_without_resuming_old_task() {
        SERVICE.with(|cell| {
            let mut s = cell.borrow_mut();
            *s = Service::default();
            s.consent.allow("task-a", 0, 100);
        });
        revoke();
        SERVICE.with(|cell| assert!(!cell.borrow_mut().consent.check("task-a", 0, 101)));
    }
    #[test]
    fn pause_is_call_bound_and_does_not_revoke_another_task() {
        SERVICE.with(|cell| {
            let mut s = cell.borrow_mut();
            *s = Service::default();
            s.active = Some((10, "call-a".into(), "task-a".into()));
            s.consent.allow("task-a", 0, 100);
        });
        pause_call("call-b");
        SERVICE.with(|cell| assert!(cell.borrow_mut().consent.check("task-a", 0, 101)));
        pause_call("call-a");
        SERVICE.with(|cell| {
            let mut s = cell.borrow_mut();
            assert!(!s.consent.check("task-a", 0, 102));
            assert_eq!(s.paused_call.as_deref(), Some("call-a"));
        });
    }
}

#[cfg(test)]
mod panel_layout_tests {
    use super::{app_name_from_title, centered_origin};
    use windows::Win32::Foundation::RECT;

    #[test]
    fn app_name_takes_the_tail_after_the_last_separator() {
        assert_eq!(app_name_from_title("无标题 - Notepad"), "Notepad");
        assert_eq!(app_name_from_title("cookie.txt - Notepad"), "Notepad");
        assert_eq!(
            app_name_from_title("优酷-电视剧频道 - Google Chrome"),
            "Google Chrome"
        );
    }

    #[test]
    fn app_name_keeps_titles_without_a_separator() {
        assert_eq!(app_name_from_title("FlClash"), "FlClash");
        assert_eq!(app_name_from_title("ZCode"), "ZCode");
        assert_eq!(app_name_from_title(" - Notepad"), "Notepad");
    }

    fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT {
            left: l,
            top: t,
            right: r,
            bottom: b,
        }
    }

    #[test]
    fn panel_centers_horizontally_and_sits_at_upper_third() {
        let work = rect(0, 0, 3840, 2160);
        let (x, y) = centered_origin(&work, 1080, 700);
        assert_eq!(x, (3840 - 1080) / 2, "horizontally centered");
        assert_eq!(y, (2160 - 700) / 3, "upper third, not true center");
    }

    #[test]
    fn panel_respects_workarea_and_keeps_a_margin() {
        // 任务栏占用的工作区(非全屏),且带偏移的副屏坐标
        let work = rect(100, 50, 2580, 1410);
        let (x, y) = centered_origin(&work, 540, 350);
        assert!(x >= work.left + 8 && y >= work.top + 8);
        assert!(x + 540 <= work.right && y + 350 <= work.bottom);
    }

    #[test]
    fn an_oversized_panel_clamps_to_the_margin_instead_of_negative() {
        let work = rect(0, 0, 800, 600);
        let (x, y) = centered_origin(&work, 1080, 700);
        assert_eq!(x, 8, "panel wider than the workarea clamps to margin");
        assert_eq!(y, 8);
    }
}
