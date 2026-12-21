//! pointer —— 物理指针动作(--physical 语义,doc 09 §6 七步链):
//! click/right-click/double-click/hover/drag/wheel + scroll 的物理兜底。
//! UIA 语义等价物见 `action`(click)与本模块 scroll_element 的 Scroll pattern 分支。

use actl_core::target::Target;
use actl_core::{CtlError, ErrorCode};
use uiautomation::UIAutomation;

use crate::locate::{Located, locate};
use crate::window::{find_window, native_hwnd, window_title_of};
use crate::{input, internal, kbd, mouse, timing};

/// 指针物理动作的参数化模型(PointerSpec,键盘侧 KeySpec 的镜像):
/// 按钮 × 点击数 × 修饰键组合的有限空间,新增操作 = 新数据而非新实现分支。
/// 修饰键与点击原子组合(按下修饰 → 点击 → 释放,自拥有自释放,同 type 纪律)。
pub enum PointerSpec {
    Click {
        button: MouseButton,
        clicks: u8,
        /// 原子持有的修饰键(ctrl+click 多选 / shift+click 范围选)
        modifiers: Vec<String>,
    },
    Hover,
    Drag {
        to: (i32, i32),
    },
    /// 轨迹拖拽(--path):首点按下、末点抬起,路径点为绝对物理像素。
    /// 两点退化为直线(但走插值路径,与 Drag 的四事件直线不同——
    /// DragPath 面向画布采样,Drag 保持既有直线行为零变更)。
    DragPath {
        points: Vec<(i32, i32)>,
    },
    /// 定时轨迹拖拽(--human):事件间隔按 TimedPoint 时间轴睡眠,
    /// 速度剖面(行为面)由 actl-core 轨迹整形器携带;终点精确落位。
    DragTimed {
        points: Vec<actl_core::trajectory::TimedPoint>,
    },
    Wheel {
        notches: i32,
    },
}

pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// 兼容层:旧扁平变体的构造便捷(PointerSpec 的数据糖)。
pub enum PointerAction {
    LeftClick,
    RightClick,
    DoubleClick,
    TripleClick,
    MiddleClick,
    ClickWith { modifiers: Vec<String> },
    Hover,
    Drag { to: (i32, i32) },
    Wheel { notches: i32 },
}

impl PointerAction {
    pub fn to_spec(self) -> PointerSpec {
        match self {
            PointerAction::LeftClick => PointerSpec::Click {
                button: MouseButton::Left,
                clicks: 1,
                modifiers: vec![],
            },
            PointerAction::RightClick => PointerSpec::Click {
                button: MouseButton::Right,
                clicks: 1,
                modifiers: vec![],
            },
            PointerAction::DoubleClick => PointerSpec::Click {
                button: MouseButton::Left,
                clicks: 2,
                modifiers: vec![],
            },
            PointerAction::TripleClick => PointerSpec::Click {
                button: MouseButton::Left,
                clicks: 3,
                modifiers: vec![],
            },
            PointerAction::MiddleClick => PointerSpec::Click {
                button: MouseButton::Middle,
                clicks: 1,
                modifiers: vec![],
            },
            PointerAction::ClickWith { modifiers } => PointerSpec::Click {
                button: MouseButton::Left,
                clicks: 1,
                modifiers,
            },
            PointerAction::Hover => PointerSpec::Hover,
            PointerAction::Drag { to } => PointerSpec::Drag { to },
            PointerAction::Wheel { notches } => PointerSpec::Wheel { notches },
        }
    }
}

pub fn pointer_physical(
    app: Option<&str>,
    target: &Target,
    near: Option<&str>,
    action: PointerAction,
    no_activate: bool,
) -> Result<(crate::locate::ResolvedInfo, (i32, i32), bool), CtlError> {
    crate::feedback::check_stop()?;
    let _dpi = crate::capture::Pmv2Guard::enter();
    let loc = locate(app, target, near)?;
    // COM 工作(可见性/可点性/命中检查/注入前核验)与 Release 都在区内
    // (inner 拿引用,早退 Err 也经 wrapper 的 into_info 覆盖——析构纪律)。
    let _watchdog = crate::watchdog::enter();
    let result = pointer_physical_inner(&loc, target, action, no_activate);
    let info = loc.into_info();
    result.map(|(point, scrolled)| (info, point, scrolled))
}

fn pointer_physical_inner(
    loc: &Located,
    target: &Target,
    action: PointerAction,
    no_activate: bool,
) -> Result<((i32, i32), bool), CtlError> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, WindowFromPoint};

    let scrolled = ensure_visible(&loc.element);
    // clickable point 缺失时的受控退化:BoundingRectangle 中心 + 命中检查把关
    // (mmui/Qt 导航图标等不暴露 clickable point;命中检查不过仍拒,fail-closed 保留)
    let point = match loc.element.get_clickable_point().ok().flatten() {
        Some(p) => p,
        None => {
            let r = loc.element.get_bounding_rectangle().map_err(|_| {
                CtlError::new(
                    ErrorCode::NotActionable,
                    format!(
                        "{} ({}) exposes neither clickable point nor bounding rectangle",
                        target.describe(),
                        loc.role
                    ),
                )
            })?;
            uiautomation::types::Point::new(
                (r.get_left() + r.get_right()) / 2,
                (r.get_top() + r.get_bottom()) / 2,
            )
        }
    };
    let (px, py) = (point.get_x(), point.get_y());

    // 命中检查:坐标处最顶层窗口的根 == 目标窗口根。两条判据任一满足:
    // ①根 HWND 相等(精确;空 Win32 标题窗——任务栏 Shell_TrayWnd 标题是
    //   空串、「任务栏」只是 UIA Name,标题比对结构性失配,HWND 是唯一
    //   可靠通道,2026-10-14 托盘轮实证);
    // ②根标题相等(WinUI 三件套框架/CoreWindow 分属不同 HWND 会让严格
    //   HWND 比对必然失败,标题同窗判过,实测)。
    let auto = UIAutomation::new().map_err(internal)?;
    let walker = auto.create_tree_walker().map_err(internal)?;
    // 目标窗口 HWND:①从元素沿父链爬到第一个带句柄的元素;②部分 provider
    // 不暴露 NativeWindowHandle(实测记事本),按窗口标题兜底重解析。
    // hwnd 供 --no-activate 的样式守护使用(取 GA_ROOT 根)。
    // 空标题窗(任务栏类):标题通道给空串,HWND 判据兜底,不再报
    // no native handle——句柄在,命中检查照做。
    let (target_title, target_hwnd) = {
        let mut root = loc.element.clone();
        while native_hwnd(&root).is_none() {
            match walker.get_parent(&root) {
                Ok(p) => root = p,
                Err(_) => break,
            }
        }
        let title = native_hwnd(&root).and_then(window_title_of);
        match title {
            Some(t) => (t, native_hwnd(&root)),
            None => {
                let w = find_window(&auto, &walker, &loc.window_title).ok();
                let hwnd = w.as_ref().and_then(native_hwnd);
                match hwnd {
                    Some(h) => (hwnd.and_then(window_title_of).unwrap_or_default(), Some(h)),
                    None => {
                        return Err(CtlError::new(
                            ErrorCode::NotActionable,
                            "target window has no native handle for hit-checking",
                        ));
                    }
                }
            }
        }
    };
    let root_of = |hwnd: windows::Win32::Foundation::HWND| {
        let r = unsafe { GetAncestor(hwnd, GA_ROOT) };
        (!r.0.is_null()).then_some(r)
    };
    let hit = unsafe { WindowFromPoint(POINT { x: px, y: py }) };
    let hit_root = (!hit.0.is_null()).then_some(hit).and_then(root_of);
    let target_root = target_hwnd.and_then(root_of);
    let hit_ok = hit_root.is_some_and(|r| {
        Some(r) == target_root
            || (!target_title.is_empty()
                && window_title_of(r).as_deref() == Some(target_title.as_str()))
    });
    if !hit_ok {
        return Err(CtlError::new(
            ErrorCode::NotActionable,
            format!(
                "clickable point ({px},{py}) is occupied by another window \
                 (occluded or minimized); refusing physical pointer action"
            ),
        ));
    }

    let bounds = crate::feedback::target(&loc.element, &loc.window_title).bounds;
    // --no-activate 的样式目标:命中检查用的窗口根(样式必须挂在根上才拦得住激活)
    let bg_hwnd = no_activate
        .then(|| {
            target_hwnd
                .map(|h| unsafe { GetAncestor(h, GA_ROOT) })
                .filter(|r| !r.0.is_null())
                .map(|r| r.0 as isize)
        })
        .flatten();
    inject_pointer_at(px, py, action.to_spec(), &loc.window_title, bg_hwnd, || {
        crate::feedback::check_stop()?;
        let hit = unsafe { WindowFromPoint(POINT { x: px, y: py }) };
        let hr = root_of(hit);
        let ok = hr.is_some_and(|r| {
            Some(r) == target_root
                || (!target_title.is_empty()
                    && window_title_of(r).as_deref() == Some(target_title.as_str()))
        });
        if !ok || crate::feedback::target(&loc.element, &loc.window_title).bounds != bounds {
            return Err(CtlError::new(
                ErrorCode::NotActionable,
                "pointer target changed during preparation",
            ));
        }
        Ok(())
    })?;
    Ok(((px, py), scrolled))
}

/// 物理注入公共尾段:输入占用锁 → 修饰键空置检查 → 一批 SendInput。
/// 元素路径(pointer_physical)与坐标路径(pointer_at_physical)共用,
/// 锁与护栏语义不分叉。`bg_hwnd = Some(根 HWND)` 时启用 --no-activate:
/// 置 `WS_EX_NOACTIVATE` 后注入,结束恢复(bg_style journal 兜底崩溃残留)。
fn inject_pointer_at(
    px: i32,
    py: i32,
    spec: PointerSpec,
    window: &str,
    bg_hwnd: Option<isize>,
    validate: impl Fn() -> Result<(), CtlError>,
) -> Result<(), CtlError> {
    let _lock = input::InputLock::acquire(timing().lock_wait_ms)?;
    // 修饰键空置检查:ctrl 按住时的物理点击 = ctrl+click(语义劫持)
    kbd::wait_modifiers_clear()?;
    let (kind, keyboard, destination) = match &spec {
        PointerSpec::Click { modifiers, .. } => ("click", !modifiers.is_empty(), None),
        PointerSpec::Hover => ("hover", false, None),
        PointerSpec::Drag { to } => ("drag", false, Some([to.0, to.1])),
        PointerSpec::DragPath { points } => {
            let last = points.last().copied().unwrap_or((px, py));
            ("drag", false, Some([last.0, last.1]))
        }
        PointerSpec::DragTimed { points } => {
            let last = points
                .last()
                .map(|point| (point.x, point.y))
                .unwrap_or((px, py));
            ("drag", false, Some([last.0, last.1]))
        }
        PointerSpec::Wheel { .. } => ("scroll", false, None),
    };
    let mut action = crate::feedback::prepare(
        kind,
        actl_core::activity::InputEffects {
            pointer: true,
            keyboard,
            ..Default::default()
        },
        actl_core::activity::ActionTarget {
            window: Some(window.into()),
            point: Some([px, py]),
            destination,
            ..Default::default()
        },
    )?;
    validate()?;
    kbd::wait_modifiers_clear()?;
    validate()?;
    // --no-activate:两道复核全过后才置位(最小化暴露窗口)。守护声明于
    // InputLock 之后 → Drop 先于锁释放,恢复发生在持锁段内。注入会把光标
    // 移到点击点,非 drag 动作完成后送回原位(用户桌面整洁;恢复失败
    // 不影响已完成的动作)。
    let _bg = bg_hwnd
        .map(|h| {
            crate::bg_style::NoActivateGuard::enter(h, &actl_core::state::SignalPaths::default())
        })
        .transpose()?;
    let saved_cursor = bg_hwnd.is_some().then(mouse::cursor_pos).flatten();
    let is_drag = matches!(
        spec,
        PointerSpec::Drag { .. } | PointerSpec::DragPath { .. } | PointerSpec::DragTimed { .. }
    );
    action.executing();
    match spec {
        PointerSpec::Click {
            button,
            clicks,
            modifiers,
        } => {
            // 修饰键与点击原子组合:按下修饰 → N 次点击 → 释放修饰,一批注入
            let mut events = kbd::modifier_hold_events(&modifiers, true)?;
            for _ in 0..clicks {
                events.extend(mouse::click_events_for(&button, px, py));
            }
            events.extend(kbd::modifier_hold_events(&modifiers, false)?);
            mouse::send_mixed(events)?;
        }
        PointerSpec::Hover => mouse::move_to(px, py)?,
        PointerSpec::Drag { to: (tx, ty) } => mouse::drag_to(px, py, tx, ty)?,
        PointerSpec::DragPath { points } => mouse::drag_path(&points)?,
        PointerSpec::DragTimed { points } => mouse::drag_timed(&points)?,
        PointerSpec::Wheel { notches } => mouse::wheel_at(px, py, notches)?,
    }
    action.delivered();
    // --no-activate 的收尾:把光标送回用户原位(drag 的落点有语义,不送回;
    // 送回失败不影响已完成的动作,静默)。
    if let (Some((sx, sy)), false) = (saved_cursor, is_drag) {
        let _ = mouse::move_to(sx, sy);
    }
    Ok(())
}

/// 坐标点击(xy: 目标)的结果上报。
pub struct CoordOutcome {
    pub window_title: String,
    /// 注入的屏幕绝对坐标(物理像素)
    pub point: (i32, i32),
    /// 窗口原点(xyw: 路径回填;xy: 为 None)——与 point 相加即相对偏移,
    /// 判读"点的像素来自截图哪个位置"不用回溯(2026-10-13 Fix B)。
    pub origin: Option<(i32, i32)>,
}

/// 坐标物理动作(xy: 目标,视觉兜底的"手"):无元素定位,窗口边界守卫 +
/// 命中检查后注入。坐标来自调用方(screenshot+VLM/人),core 不做视觉。
///
/// 守卫(比元素路径多一重边界检查——无语义目标可校验时的防漂移手段):
/// ① 全程 PMv2 线程上下文(与 screenshot 同坐标系,坐标即截图物理像素);
/// ② 坐标必须落在 --app 窗口**当前** bounds 内(DWM 可见边界优先)——
///    窗口移动/最小化即拒,不点窗外的东西;
/// ③ WindowFromPoint 命中窗口须属于目标(遮挡检查,与元素路径同款)。
pub fn pointer_at_physical(
    app: &str,
    x: i32,
    y: i32,
    action: PointerAction,
    no_activate: bool,
) -> Result<CoordOutcome, CtlError> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dwm::DWMWA_EXTENDED_FRAME_BOUNDS;
    use windows::Win32::UI::WindowsAndMessaging::{
        GA_ROOT, GetAncestor, GetWindowRect, IsIconic, WindowFromPoint,
    };

    crate::feedback::check_stop()?;
    let _dpi = crate::capture::Pmv2Guard::enter();
    let auto = UIAutomation::new().map_err(internal)?;
    let walker = auto.create_tree_walker().map_err(internal)?;
    let win = find_window(&auto, &walker, app)?;
    let title = win.get_name().unwrap_or_default();
    let hwnd = native_hwnd(&win).ok_or_else(|| {
        CtlError::new(
            ErrorCode::NotActionable,
            "target window has no native handle for the coordinate guard",
        )
    })?;
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return Err(CtlError::new(
            ErrorCode::NotActionable,
            "target window is minimized - restore it before coordinate clicks",
        ));
    }
    // bounds:DWM 可见边界优先(最大化窗口的 GetWindowRect 含屏外阴影),
    // 与 screenshot --app 的裁剪口径一致
    let mut r = RECT::default();
    let dwm_ok = unsafe {
        windows::Win32::Graphics::Dwm::DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok()
        && r.right > r.left;
    if !dwm_ok {
        unsafe { GetWindowRect(hwnd, &mut r) }
            .map_err(|e| CtlError::internal(format!("GetWindowRect: {e}")))?;
    }
    if x < r.left || x >= r.right || y < r.top || y >= r.bottom {
        return Err(CtlError::new(
            ErrorCode::NotActionable,
            format!(
                "point ({x},{y}) lies outside target window bounds [{},{}) x [{},{}) - the window may have moved; re-screenshot and recompute the coordinate",
                r.left, r.right, r.top, r.bottom
            ),
        ));
    }
    // 命中检查:坐标处最顶层窗口的根 == 目标窗口根(遮挡拒绝)。双判据任一
    // 满足:①根 HWND 相等(空 Win32 标题窗——任务栏 Shell_TrayWnd 标题空串,
    // 标题比对结构性失配,HWND 是唯一可靠通道,2026-10-14 托盘轮实证);
    // ②根标题相等(WinUI 三件套跨 HWND 同窗)。都不满足才拒绝。
    let hit = unsafe { WindowFromPoint(POINT { x, y }) };
    let hit_root = (!hit.0.is_null()).then_some(hit).and_then(|h| {
        let root = unsafe { GetAncestor(h, GA_ROOT) };
        (!root.0.is_null()).then_some(root)
    });
    let target_root = {
        let r = unsafe { GetAncestor(hwnd, GA_ROOT) };
        (!r.0.is_null()).then_some(r)
    };
    let hit_ok = hit_root.is_some_and(|r| {
        Some(r) == target_root
            || (!title.is_empty() && window_title_of(r).as_deref() == Some(title.as_str()))
    });
    if !hit_ok {
        return Err(CtlError::new(
            ErrorCode::NotActionable,
            format!(
                "point ({x},{y}) is occupied by another window (occluded); refusing                  physical pointer action",
            ),
        ));
    }
    let mut before = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut before) }.map_err(internal)?;
    // --no-activate 的样式目标:坐标守卫的窗口根
    let bg_hwnd = no_activate
        .then(|| {
            let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
            (!root.0.is_null()).then_some(root.0 as isize)
        })
        .flatten();
    inject_pointer_at(x, y, action.to_spec(), &title, bg_hwnd, || {
        crate::feedback::check_stop()?;
        let mut current = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut current) }.map_err(internal)?;
        let hit = unsafe { WindowFromPoint(POINT { x, y }) };
        let hit_root = {
            let r = unsafe { GetAncestor(hit, GA_ROOT) };
            (!r.0.is_null()).then_some(r)
        };
        let ok = hit_root.is_some_and(|r| {
            Some(r) == target_root
                || (!title.is_empty() && window_title_of(r).as_deref() == Some(title.as_str()))
        });
        if unsafe { IsIconic(hwnd) }.as_bool()
            || current != before
            || x < current.left
            || x >= current.right
            || y < current.top
            || y >= current.bottom
            || !ok
        {
            return Err(CtlError::new(
                ErrorCode::NotActionable,
                "coordinate target changed during preparation",
            ));
        }
        Ok(())
    })?;
    Ok(CoordOutcome {
        window_title: title,
        point: (x, y),
        origin: None,
    })
}

/// xyw: 窗口相对坐标的屏幕换算(2026-10-13 Fix B,docs/83 §8):原点=目标窗口
/// DWM extended frame bounds 左上角——与 `screenshot --app` 的裁剪口径同源
/// (pointer_at_physical 守卫注释已明说一致),因此"screenshot --app 像素图上
/// 第 (wx,wy) 像素"与 `xyw:wx,wy` 完全同锚,agent 零换算。守卫/命中检查/
/// 急停全部复用 pointer_at_physical;本函数只做 origin 一次 DWM 调用 + 加法。
/// 越界(wx/wy 超出窗口宽高)由 pointer_at_physical 的 bounds 守卫兜底
/// (换算后的屏幕点在窗外 → 诚实拒绝并提示重截)。
pub fn pointer_at_window(
    app: &str,
    wx: i32,
    wy: i32,
    action: PointerAction,
    no_activate: bool,
) -> Result<CoordOutcome, CtlError> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

    crate::feedback::check_stop()?;
    let _dpi = crate::capture::Pmv2Guard::enter();
    let auto = UIAutomation::new().map_err(internal)?;
    let walker = auto.create_tree_walker().map_err(internal)?;
    let win = find_window(&auto, &walker, app)?;
    let hwnd = native_hwnd(&win).ok_or_else(|| {
        CtlError::new(
            ErrorCode::NotActionable,
            "target window has no native handle for window-relative coordinates",
        )
    })?;
    // 原点与 pointer_at_physical 的 bounds 同源:DWM 可见边界优先,退化 GetWindowRect
    let mut r = RECT::default();
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok()
        && r.right > r.left;
    if !dwm_ok {
        unsafe { GetWindowRect(hwnd, &mut r) }
            .map_err(|e| CtlError::internal(format!("GetWindowRect: {e}")))?;
    }
    let (sx, sy) = (r.left + wx, r.top + wy);
    let mut out = pointer_at_physical(app, sx, sy, action, no_activate)?;
    // 证据:窗口原点入 envelope——判读"点在哪/怎么来的"不用回溯
    out.point = (sx, sy);
    out.origin = Some((r.left, r.top));
    Ok(out)
}

/// offscreen 元素尝试 ScrollItemPattern::ScrollIntoView(P1,虚拟化定位配套)。
/// 返回是否执行过滚动;滚动失败静默跳过——由后续 clickable point / 命中检查
/// 如实失败,不做"看不见也硬打"的猜测。滚动后等一拍让容器重绘再取坐标。
fn ensure_visible(elem: &uiautomation::UIElement) -> bool {
    use uiautomation::patterns::UIScrollItemPattern;

    if !elem.is_offscreen().unwrap_or(false) {
        return false;
    }
    let scrolled = elem
        .get_pattern::<UIScrollItemPattern>()
        .and_then(|p| p.scroll_into_view())
        .is_ok();
    if scrolled {
        std::thread::sleep(std::time::Duration::from_millis(timing().poll_ms));
    }
    scrolled
}

/// click --physical 的便捷入口(物理左键)。
pub fn click_physical(
    app: Option<&str>,
    target: &Target,
    near: Option<&str>,
) -> Result<(crate::locate::ResolvedInfo, (i32, i32), bool), CtlError> {
    pointer_physical(app, target, near, PointerAction::LeftClick, false)
}

/// 轨迹拖拽的结果载荷。
pub struct DragPathOutcome {
    pub from: String,
    pub start: (i32, i32),
    pub end: (i32, i32),
    pub window: String,
}

/// 轨迹拖拽(--path):from/to 可为元素或 `xy:` 坐标(坐标对坐标=框选/画布直连,
/// 两端均过窗口边界守卫);路径点为绝对物理像素,插值后一批注入。
/// 返回 DragPathOutcome(见 struct)。
pub fn drag_path_physical(
    app: Option<&str>,
    from: &Target,
    to: &Target,
    waypoints: &[(i32, i32)],
    human_seed: Option<u64>,
) -> Result<DragPathOutcome, CtlError> {
    if waypoints.is_empty() && !matches!((from, to), (Target::Coord(_, _), Target::Coord(_, _))) {
        return Err(CtlError::protocol(
            "drag --path requires at least one waypoint (xy:→xy: drags may omit it)",
        ));
    }
    let (start, end, window) = match (from, to) {
        (Target::Coord(fx, fy), Target::Coord(tx, ty)) => {
            let app = app.ok_or_else(|| {
                CtlError::protocol(
                    "coordinate drag (marquee/canvas) requires --app for the window guard",
                )
            })?;
            let (title, rect) = window_bounds_for_coords(app, *fx, *fy)?;
            guard_point(&title, &rect, *tx, *ty)?;
            ((*fx, *fy), (*tx, *ty), title)
        }
        _ => {
            // 元素模式:沿用 drag_physical 的定位语义,取两端 clickable point
            let (_, (fx, fy), _) = pointer_physical(app, from, None, PointerAction::Hover, false)?;
            let to_loc = locate(app, to, None)?;
            // 目标端 COM 工作与 Release 在区内(元素分支;坐标分支无 COM)。
            let _guard = crate::watchdog::enter();
            let _ = ensure_visible(&to_loc.element);
            let point = match to_loc.element.get_clickable_point().ok().flatten() {
                Some(dest) => (dest.get_x(), dest.get_y()),
                None => {
                    // 显式 Release 进区内再返回错误(早退路径同理)。
                    let _info = to_loc.into_info();
                    return Err(CtlError::new(
                        ErrorCode::NotActionable,
                        format!(
                            "{} exposes no clickable point for drag destination",
                            to.describe()
                        ),
                    ));
                }
            };
            let win = to_loc.window_title.clone();
            // 释放进区内:后续 inject 无 COM 区段,但 Release 不应裸奔。
            let _ = to_loc.into_info();
            ((fx, fy), point, win)
        }
    };
    let mut points = Vec::with_capacity(waypoints.len() + 2);
    points.push(start);
    points.extend_from_slice(waypoints);
    points.push(end);
    // --human:轨迹整形器替换直线/waypoints(种子确定;终点精确落位),
    // 事件间隔按时间轴睡眠(mouse::drag_timed)。waypoints 与 --human
    // 互斥由 CLI 层裁决。
    let spec = match human_seed {
        Some(seed) => PointerSpec::DragTimed {
            points: actl_core::trajectory::human_drag(start, end, seed),
        },
        None => PointerSpec::DragPath { points },
    };
    let timed_points = match &spec {
        PointerSpec::DragTimed { points } => points.iter().map(|p| (p.x, p.y)).collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    inject_pointer_at(start.0, start.1, spec, &window, None, || {
        crate::feedback::check_stop()?;
        if let Some(hwnd) = app.and_then(|anchor| anchor.strip_prefix("hwnd:"))
            && let Ok(hwnd) = crate::window::parse_hwnd(hwnd)
            && !timed_points.is_empty()
        {
            use windows::Win32::Foundation::{HWND, POINT};
            use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, WindowFromPoint};
            let expected = HWND(hwnd as *mut _);
            for &(x, y) in &timed_points {
                let hit = unsafe { WindowFromPoint(POINT { x, y }) };
                if unsafe { GetAncestor(hit, GA_ROOT) } != expected {
                    return Err(CtlError::new(
                        ErrorCode::NotActionable,
                        "drag path is outside or covered",
                    ));
                }
            }
        }
        // 与坐标点击同源的准备期复核:窗口未动且路径点仍在窗内
        let current = window_bounds_by_title(&window)?;
        for (x, y) in waypoints {
            if *x < current.left || *x >= current.right || *y < current.top || *y >= current.bottom
            {
                return Err(CtlError::new(
                    ErrorCode::NotActionable,
                    "window moved: a drag waypoint now lies outside the target window",
                ));
            }
        }
        Ok(())
    })?;
    Ok(DragPathOutcome {
        from: from.describe(),
        start,
        end,
        window,
    })
}

/// 按 --app 解析窗口并返回标题与 DWM 边界(坐标守卫共用)。
fn window_bounds_for_coords(
    app: &str,
    x: i32,
    y: i32,
) -> Result<(String, windows::Win32::Foundation::RECT), CtlError> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic};
    let auto = uiautomation::UIAutomation::new().map_err(internal)?;
    let walker = auto.create_tree_walker().map_err(internal)?;
    let win = find_window(&auto, &walker, app)?;
    let title = win.get_name().unwrap_or_default();
    let hwnd = native_hwnd(&win).ok_or_else(|| {
        CtlError::new(
            ErrorCode::NotActionable,
            "target window has no native handle for the coordinate guard",
        )
    })?;
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return Err(CtlError::new(
            ErrorCode::NotActionable,
            "target window is minimized - restore it before coordinate drags",
        ));
    }
    let mut r = RECT::default();
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok()
        && r.right > r.left;
    if !dwm_ok {
        unsafe { GetWindowRect(hwnd, &mut r) }
            .map_err(|e| CtlError::internal(format!("GetWindowRect: {e}")))?;
    }
    guard_point(&title, &r, x, y)?;
    Ok((title, r))
}

/// 单点守卫:边界内 + 未被它窗遮挡;返回守卫后的边界供复用。
fn guard_point(
    title: &str,
    rect: &windows::Win32::Foundation::RECT,
    x: i32,
    y: i32,
) -> Result<windows::Win32::Foundation::RECT, CtlError> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, WindowFromPoint};
    if x < rect.left || x >= rect.right || y < rect.top || y >= rect.bottom {
        return Err(CtlError::new(
            ErrorCode::NotActionable,
            format!(
                "point ({x},{y}) lies outside target window bounds [{},{}) x [{},{}) - the window may have moved; re-screenshot and recompute the coordinate",
                rect.left, rect.right, rect.top, rect.bottom
            ),
        ));
    }
    let hit = unsafe { WindowFromPoint(POINT { x, y }) };
    let hit_title = (!hit.0.is_null()).then_some(hit).and_then(|h| {
        let root = unsafe { GetAncestor(h, GA_ROOT) };
        (!root.0.is_null())
            .then_some(root)
            .and_then(window_title_of)
    });
    if hit_title.as_deref() != Some(title) {
        return Err(CtlError::new(
            ErrorCode::NotActionable,
            format!(
                "point ({x},{y}) is occupied by another window (occluded); refusing physical drag"
            ),
        ));
    }
    Ok(*rect)
}

/// 按标题重取窗口边界(准备期复核用;找不到窗=目标已消失)。
fn window_bounds_by_title(title: &str) -> Result<windows::Win32::Foundation::RECT, CtlError> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let auto = uiautomation::UIAutomation::new().map_err(internal)?;
    let walker = auto.create_tree_walker().map_err(internal)?;
    let win = find_window(&auto, &walker, title)?;
    let hwnd = native_hwnd(&win)
        .ok_or_else(|| CtlError::new(ErrorCode::NotActionable, "target window handle gone"))?;
    let mut r = RECT::default();
    let dwm_ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .is_ok()
        && r.right > r.left;
    if !dwm_ok {
        unsafe { GetWindowRect(hwnd, &mut r) }
            .map_err(|e| CtlError::internal(format!("GetWindowRect: {e}")))?;
    }
    Ok(r)
}

/// 拖拽:from/to 各自定位取 clickable point,from 侧命中检查后一批注入。
pub fn drag_physical(
    app: Option<&str>,
    from: &Target,
    from_near: Option<&str>,
    to: &Target,
    to_near: Option<&str>,
) -> Result<(crate::locate::ResolvedInfo, (i32, i32), bool), CtlError> {
    let (from_info, (fx, fy), from_scrolled) =
        pointer_physical(app, from, from_near, PointerAction::Hover, false)?;
    let to_loc = locate(app, to, to_near)?;
    let source = locate(app, from, from_near)?;
    // 目标端/源端 COM 工作与 Release 在区内;注入回调只做 Win32 命中检查
    // (无 COM 区段,不清单槽)。
    let _watchdog = crate::watchdog::enter();
    let to_scrolled = ensure_visible(&to_loc.element);
    let point = match to_loc.element.get_clickable_point().ok().flatten() {
        Some(dest) => (dest.get_x(), dest.get_y()),
        None => {
            // 早退路径:先区内释放两处元素再返回错误。
            let _ = to_loc.into_info();
            let _ = source.into_info();
            return Err(CtlError::new(
                ErrorCode::NotActionable,
                format!(
                    "{} exposes no clickable point for drag destination",
                    to.describe()
                ),
            ));
        }
    };
    let before = crate::feedback::target(&source.element, &source.window_title).bounds;
    let dest_before = crate::feedback::target(&to_loc.element, &to_loc.window_title).bounds;
    inject_pointer_at(
        fx,
        fy,
        PointerSpec::Drag { to: point },
        &source.window_title,
        None,
        || {
            use windows::Win32::Foundation::POINT;
            use windows::Win32::UI::WindowsAndMessaging::{GA_ROOT, GetAncestor, WindowFromPoint};
            let hit = unsafe { WindowFromPoint(POINT { x: fx, y: fy }) };
            let end = unsafe {
                WindowFromPoint(POINT {
                    x: point.0,
                    y: point.1,
                })
            };
            if window_title_of(unsafe { GetAncestor(hit, GA_ROOT) }).as_deref()
                != Some(source.window_title.as_str())
                || window_title_of(unsafe { GetAncestor(end, GA_ROOT) }).as_deref()
                    != Some(to_loc.window_title.as_str())
                || crate::feedback::target(&source.element, &source.window_title).bounds != before
                || crate::feedback::target(&to_loc.element, &to_loc.window_title).bounds
                    != dest_before
            {
                return Err(CtlError::new(
                    ErrorCode::NotActionable,
                    "drag target changed during preparation",
                ));
            }
            crate::feedback::check_stop()
        },
    )?;
    // 区内释放(原实现行尾第三次重定位只为了返回 Located——元数据用 from 侧即可)。
    let _ = to_loc.into_info();
    let _ = source.into_info();
    Ok((from_info, (fx, fy), from_scrolled || to_scrolled))
}

/// scroll:UIA Scroll pattern 优先(容器语义,后台);无 pattern → 物理滚轮。
/// 返回 (via, 行数) 供上报。
pub fn scroll_element(
    app: Option<&str>,
    target: &Target,
    near: Option<&str>,
    notches: i32,
    semantic_only: bool,
) -> Result<(crate::locate::ResolvedInfo, &'static str), CtlError> {
    use uiautomation::patterns::UIScrollPattern;
    use uiautomation::types::ScrollAmount;

    let loc = locate(app, target, near)?;
    // Scroll pattern 调用与 Release 在区内完成;物理兜底(pointer_physical
    // 自带看门狗,其 enter/drop 会清零单槽)必须放在 into_info 之后——两段式。
    let _watchdog = crate::watchdog::enter();
    let mut uia_ok = false;
    if let Ok(scroll) = loc.element.get_pattern::<UIScrollPattern>() {
        // 位移核验(2026-10-14 微信搜一搜轮实证):Chromium 页上 uia-scroll
        // 报 Ok 但视野零位移(元素宣称 Scroll pattern 却滚自己的空容器),
        // 收割循环把通道故障误判为「内容封顶」。前后 vertical percent 比对:
        // 未动且不在目标边界 = 假位移,落物理滚轮;percent 不可读 = 无法核验,
        // 维持原判(诚实边界);notches>=0 朝开头(边界 0%),<0 朝末尾(100%)。
        let percent_before = scroll.get_vertical_scroll_percent().ok();
        // notches 语义与物理滚轮对齐(正=向上/朝列表头):UIA 分支按
        // Increment/Decrement 的"朝末尾/朝开头"语义映射——原实现
        // notches>=0→SmallIncrement 把 --up 滚成了向下,与物理分支反向
        // (2026-10-08 修;真机核验见 collect 验收轮)。
        let amount = if notches >= 0 {
            ScrollAmount::SmallDecrement
        } else {
            ScrollAmount::SmallIncrement
        };
        // pattern 宣称支持但调用失败(实测记事本 Document)→ 物理滚轮兜底
        let target = crate::feedback::target(&loc.element, &loc.window_title);
        let mut authorized = if semantic_only {
            Some(crate::feedback::prepare(
                "scroll",
                Default::default(),
                target.clone(),
            )?)
        } else {
            None
        };
        let mut feedback = authorized.is_none().then(|| {
            actl_core::signal_session::ActionGuard::begin("scroll", Default::default(), target)
        });
        crate::feedback::check_stop()?;
        let journal = match authorized.as_mut() {
            Some(guard) => &mut **guard,
            None => feedback
                .as_mut()
                .ok_or_else(|| CtlError::internal("scroll feedback unavailable"))?,
        };
        journal.executing();
        let mut ok = true;
        for _ in 0..notches.abs() {
            if semantic_only {
                crate::feedback::check_stop()?;
            }
            if scroll
                .scroll(uiautomation::types::ScrollAmount::NoAmount, amount)
                .is_err()
            {
                ok = false;
                break;
            }
        }
        if ok {
            journal.delivered();
            let percent_after = scroll.get_vertical_scroll_percent().ok();
            uia_ok = match (percent_before, percent_after) {
                (Some(b), Some(a)) => {
                    let moved = (b - a).abs() > 0.01;
                    let at_boundary = if notches >= 0 { a <= 0.01 } else { a >= 99.99 };
                    moved || at_boundary
                }
                // percent 读不出(部分 provider)→ 无法核验,维持原判
                _ => true,
            };
        }
    }
    let info = loc.into_info();
    if uia_ok {
        return Ok((info, "uia-scroll"));
    }
    if semantic_only {
        return Err(CtlError::new(
            ErrorCode::NotActionable,
            "snapshot-bound semantic scroll was unavailable or could not be verified",
        ));
    }
    // 物理兜底:滚轮打在元素 clickable point 上
    let _ = pointer_physical(app, target, near, PointerAction::Wheel { notches }, false)?;
    Ok((info, "physical-wheel"))
}
