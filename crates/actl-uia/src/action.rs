//! action —— 语义动作执行:click(pattern 分发)、type/press(键盘注入 +
//! verify-then-inject 护栏)、set-value(Value pattern 直写)。
//! 物理指针动作见 `pointer`;读取与断言见 `read`。

use actl_core::keys::KeySpec;
use actl_core::target::Target;
use actl_core::{CtlError, ErrorCode};
use uiautomation::patterns::{
    UIExpandCollapsePattern, UIInvokePattern, UISelectionItemPattern, UITogglePattern,
    UIValuePattern,
};
use uiautomation::{UIAutomation, UIElement, UITreeWalker};

use crate::locate::{Located, locate};
use crate::read::set_clipboard_text;
use crate::window::{find_window, focus_window};
use crate::{input, internal, kbd, timing};

/// 键盘命令家族说明:type/press 走 SendInput 键盘事件(键盘语义命令的执行本体,
/// 非物理"兜底",ADR-007 的 --physical 约束针对 click/scroll 等 UIA 等价物的兜底路径)。
pub struct InputResult {
    pub window_title: String,
    pub role: String,
    pub name: Option<String>,
    /// 宿主容器形态信号(docs/83 Phase 2,2026-10-13 VMware 硬件页实证):
    /// 目标是 ComboBox 的子 Edit 时,set-value 写入子 Edit **不一定被
    /// ComboBox 采纳**(Win32 形态需焦点离开才提交 ValuePattern)——
    /// 上报 Some("ComboBox") 让 agent 在值未生效时先 dispatch focus out
    /// (`press tab`)或改用 `select`;None = 直写控件本体(写入即生效)。
    pub host_control: Option<&'static str>,
    /// RangeValue 写入的值域元数据(2026-10-14 Slider 轮):
    /// `{value, minimum, maximum, readonly}` —— Slider/进度条类控件
    /// 的写后回读面;None = 走了 ValuePattern 文本路径(无值域概念)。
    pub range: Option<serde_json::Value>,
}

impl From<&Located> for InputResult {
    fn from(loc: &Located) -> Self {
        Self {
            window_title: loc.window_title.clone(),
            role: loc.role.clone(),
            name: loc.name.clone(),
            host_control: None,
            range: None,
        }
    }
}

/// click:语义执行分发(06 M1 范围:Invoke/Value/Selection)。
/// Invoke 优先;无 Invoke 但支持 SelectionItem(列表项/树项/选项卡)→ select(),
/// 语义同为"点击选中"。实际使用的 pattern 随结果上报,agent 可归因。
pub fn click(
    app: Option<&str>,
    target: &Target,
    near: Option<&str>,
) -> Result<(crate::locate::ResolvedInfo, &'static str), CtlError> {
    let loc = locate(app, target, near)?;
    let _t = actl_core::trace::scope("click.pattern");
    // pattern 派发区段进 UIA 看门狗(真机实证 2026-10-05:菜单项 invoke
    // 打开 flyout 时跨进程 COM 无界阻塞——locate/identity/observation 已
    // 覆盖,动作模式调用是最后一个裸区段;20s 击杀留 stderr 标记)。
    // 2026-10-06 增补:UIElement 的 Drop(跨进程 Release)同族——单出口
    // into_info 消费式转元数据,Ok/Err 两路径的 Release 都留在区内。
    let _watchdog = crate::watchdog::enter();
    let pattern = (|| {
        if loc.element.get_pattern::<UIInvokePattern>().is_ok() {
            crate::feedback::semantic("click", &loc.element, &loc.window_title, || {
                loc.element
                    .get_pattern::<UIInvokePattern>()
                    .map_err(internal)?
                    .invoke()
                    .map_err(internal)
            })?;
            Ok("invoke")
        } else if loc.element.get_pattern::<UISelectionItemPattern>().is_ok() {
            crate::feedback::semantic("select", &loc.element, &loc.window_title, || {
                loc.element
                    .get_pattern::<UISelectionItemPattern>()
                    .map_err(internal)?
                    .select()
                    .map_err(internal)
            })?;
            Ok("selection-item")
        }
        // 复选框/开关:点击语义 = Toggle(状态翻转)
        else if loc.element.get_pattern::<UITogglePattern>().is_ok() {
            crate::feedback::semantic("toggle", &loc.element, &loc.window_title, || {
                loc.element
                    .get_pattern::<UITogglePattern>()
                    .map_err(internal)?
                    .toggle()
                    .map_err(internal)
            })?;
            Ok("toggle")
        }
        // 折叠面板/树节点:点击语义 = ExpandCollapse
        else if loc.element.get_pattern::<UIExpandCollapsePattern>().is_ok() {
            crate::feedback::semantic("expand", &loc.element, &loc.window_title, || {
                loc.element
                    .get_pattern::<UIExpandCollapsePattern>()
                    .map_err(internal)?
                    .expand()
                    .map_err(internal)
            })?;
            Ok("expand-collapse")
        } else {
            Err(CtlError::new(
                ErrorCode::NotActionable,
                format!(
                    "{} ({}) exposes none of Invoke/SelectionItem/Toggle/ExpandCollapse; \
                     scroll/focus first, try `set-value`, or `--physical` for a real click",
                    target.describe(),
                    loc.role
                ),
            ))
        }
    })();
    let info = loc.into_info();
    pattern.map(|pattern| (info, pattern))
}

/// focus:建立元素键盘焦点(UIA SetFocus,2026-10-11 spec)——补协议空档:
/// `press --target` 只**断言**焦点不建立焦点,错误提示"focus the element
/// first"引用的动词此前不存在;type 靠打字顺带聚焦但有注入副作用。
/// 读回核验:UIA focused 元素的 RuntimeId 与目标一致才算成功(有界 3 轮
/// ×120ms 容 SetFocus 异步);不符 → NOT_ACTIONABLE 带 expected/current
/// 证据(Electron find widget 拒焦/WinUI focused 视图谎报均如实暴露),
/// 指引 --physical 点击兜底。不注入任何键。
pub fn focus_element(
    app: Option<&str>,
    target: &Target,
    near: Option<&str>,
) -> Result<crate::locate::ResolvedInfo, CtlError> {
    let loc = locate(app, target, near)?;
    // SetFocus + 读回核验 + Release 都在区内(析构纪律,与 click 同形)
    let _watchdog = crate::watchdog::enter();
    loc.element.set_focus().map_err(|_| {
        CtlError::new(
            ErrorCode::NotActionable,
            format!("{} ({}) refuses UIA focus", target.describe(), loc.role),
        )
    })?;
    let expected_rid = loc.element.get_runtime_id().unwrap_or_default();
    let mut actual: Option<(String, String)> = None;
    for _ in 0..3 {
        std::thread::sleep(std::time::Duration::from_millis(120));
        let Ok(auto) = uiautomation::UIAutomation::new() else {
            break;
        };
        if let Ok(focused) = auto.get_focused_element() {
            let rid = focused.get_runtime_id().unwrap_or_default();
            if !rid.is_empty() && rid == expected_rid {
                return Ok(loc.into_info());
            }
            actual = Some((
                crate::observation::role_of(&focused)
                    .map(|r| format!("{r:?}"))
                    .unwrap_or_default(),
                crate::observation::name_of(&focused).unwrap_or_default(),
            ));
        }
    }
    let info = loc.into_info();
    Err(CtlError::with_evidence(
        ErrorCode::NotActionable,
        "focus was requested but the focused element read back differently",
        serde_json::json!({
            "reason": "focus_readback_mismatch",
            "expected": {"role": info.role, "name": info.name},
            "actual": actual.map(|(role, name)| serde_json::json!({"role": role, "name": name})),
        }),
    ))
}

/// type:定位 → SetFocus →(护栏)→ 逐字键盘输入或剪贴板粘贴。
/// `--paste`:文本经剪贴板 + ctrl+v 送达——**中文模式 IME 下唯一可靠的文本通道**
/// (UNICODE 包在 WinUI/TSF 仍会被 IME 组合改写:空格吞成上屏、标点全角化,
/// 战记实测);代价是占用共享剪贴板,输出透明上报 via 字段,不静默。
pub fn type_text(
    app: Option<&str>,
    target: &Target,
    text: &str,
    paste: bool,
    near: Option<&str>,
    verify_value: Option<&str>,
    require_empty: bool,
) -> Result<TypeOutcome, CtlError> {
    // 前台快拒绝(2026-10-11):锚窗非后台懒激活慢墙前先核对/激活/让行,
    // 守卫语义同既有 set_focus+settle,只是拒绝点提前到昂贵 locate 之前。
    if require_empty {
        crate::foreground_gate::require_input_foreground(app)?;
    } else {
        crate::foreground_gate::ensure_input_foreground(app)?;
    }
    let loc = locate(app, target, near)?;
    // SetFocus/值读回等 COM 调用与 Release 在区内(inner 引用 loc,早退 Err
    // 也经 wrapper 的 into_info 覆盖——析构纪律)。
    let _watchdog = crate::watchdog::enter();
    let result = type_text_inner(&loc, app, target, text, paste, verify_value, require_empty);
    let _ = loc.into_info();
    result
}

fn type_text_inner(
    loc: &Located,
    app: Option<&str>,
    target: &Target,
    text: &str,
    paste: bool,
    verify_value: Option<&str>,
    require_empty: bool,
) -> Result<TypeOutcome, CtlError> {
    let identity = crate::identity::identity(&loc.element);
    let _lock = input::InputLock::acquire(timing().lock_wait_ms)?;
    let mut action = crate::feedback::prepare(
        "type",
        crate::feedback::keyboard(paste, paste),
        crate::feedback::target(&loc.element, &loc.window_title),
    )?;
    if require_empty {
        crate::foreground_gate::require_input_foreground(app)?;
        if !crate::identity::same_instance(&identity, &crate::identity::identity(&loc.element)) {
            return Err(CtlError::new(
                ErrorCode::StaleRef,
                "target changed during action authorization",
            ));
        }
    }
    action.executing();
    loc.element.set_focus().map_err(|_| {
        CtlError::new(
            ErrorCode::NotActionable,
            format!(
                "{} ({}) cannot take keyboard focus",
                target.describe(),
                loc.role
            ),
        )
    })?;
    // 护栏与 press 相同:元素置焦后仍要物理前台核对,文本才允许注入。
    // 沉降轮询容忍激活过渡瞬态(空标题过渡窗/标题未就位),真抢焦仍拒。
    if app.is_some() {
        std::thread::sleep(std::time::Duration::from_millis(timing().type_focus_ms));
        let fg = kbd::foreground_settles_to(&loc.window_title);
        if fg != loc.window_title {
            return Err(actl_core::handoff::foreground_error(&loc.window_title, &fg));
        }
    }
    let _focus = crate::identity::FocusGuard::enter(&loc.element)?;
    // 输入占用锁(doc 09 §6.2):多 actl 实例互斥;持锁覆盖整个注入动作段
    let _anchor = crate::feedback::KeyboardAnchor::capture()?;
    if require_empty && crate::read::read_value(&loc.element)?.as_deref() != Some("") {
        return Err(CtlError::new(
            ErrorCode::NotActionable,
            "typing requires a readable, empty value",
        ));
    }
    crate::feedback::check_foreground(&loc.window_title)?;
    crate::feedback::check_keyboard_anchor()?;
    action.executing();
    let total = text.chars().count();
    let outcome = |delivered: usize, stopped_early: bool| TypeOutcome {
        located: loc.into(),
        delivered,
        total,
        stopped_early,
    };
    if paste {
        set_clipboard_text(text)?;
        // ctrl+v 走 VK 组合通道(IME 不拦截带修饰键组合);单次原子动作不分批
        kbd::send_key_spec(&KeySpec {
            modifiers: vec!["ctrl".into()],
            keys: vec![actl_core::keys::Key::Char('v')],
        })?;
        action.delivered();
        crate::input_verify::verify_value(&loc.element, &identity, verify_value, total)?;
        Ok(outcome(total, false))
    } else {
        // 键盘逐字通道:分批注入,批间复核物理前台——焦点被抢(真人点走/弹窗
        // 夺焦)即停在批边界并如实上报已送达量(并发输入损坏注入的四次活体
        // 实证结论,docs/spike-findings)
        let chars: Vec<char> = text.chars().collect();
        let pattern = Some(loc.window_title.clone());
        let delivered = input::send_in_segments(
            &chars,
            timing().segment_chars,
            |seg| {
                kbd::send_key_spec(&KeySpec {
                    modifiers: Vec::new(),
                    keys: seg.iter().map(|c| actl_core::keys::Key::Char(*c)).collect(),
                })
            },
            || {
                crate::identity::check_focus_anchor().is_ok()
                    && pattern
                        .as_ref()
                        .map(|p| {
                            kbd::foreground_title()
                                .map(|t| t.contains(p.as_str()))
                                .unwrap_or(false)
                        })
                        .unwrap_or(false)
            },
        )?;
        if delivered < total {
            action.partial();
        } else {
            action.delivered();
        }
        crate::input_verify::verify_value(&loc.element, &identity, verify_value, delivered)?;
        Ok(outcome(delivered, delivered < total))
    }
}

/// type 的结果:注入了多少、是否中途被焦点抢占截断(部分送达是如实上报,
/// 不是失败——ok:true + input_effects.keyboard="partial")。
pub struct TypeOutcome {
    pub located: InputResult,
    pub delivered: usize,
    pub total: usize,
    pub stopped_early: bool,
}

/// press:可选先置前台(--app)。实测链路(docs/spike-findings.md):窗口级 SetFocus
/// 只激活窗口、不建立键盘焦点(键会被丢);必须再对窗口内内容元素做**元素级** SetFocus。
/// 启发式:窗口内首个 Document/Edit;找不到(如纯按钮面板)退化为仅窗口前置。
///
/// **verify-then-inject 护栏(事故教训,docs/spike-findings.md #6)**:注入前用 Win32
/// 物理前台(GetForegroundWindow)验证前台确为目标窗口——UIA 焦点视图可能与物理前台
/// 不一致,"看起来聚焦了"不等于键会进目标。不匹配则拒绝注入,宁可失败不可错发。
pub fn press_keys(spec: &KeySpec, app: Option<&str>) -> Result<Option<String>, CtlError> {
    press_keys_targeted(spec, app, None)
}

/// With a target, assert existing focus without focusing another field/window.
pub fn press_keys_targeted(
    spec: &KeySpec,
    app: Option<&str>,
    target: Option<&Target>,
) -> Result<Option<String>, CtlError> {
    // 前台快拒绝(同 type,2026-10-11):锚窗非前台时 provider 懒激活节流,
    // 昂贵 locate 前先廉价核对+两级激活,仍非前台让行。
    if std::env::var_os("ACTL_REALTIME_FOREGROUND_HWND").is_some() {
        crate::feedback::check_stop()?;
    } else {
        crate::foreground_gate::ensure_input_foreground(app)?;
    }
    let _lock = input::InputLock::acquire(timing().lock_wait_ms)?;
    let loc = target.map(|t| locate(app, t, None)).transpose()?;
    // 目标核验(FocusGuard/元素读)与 Release 在区内;注入为键盘通道无 COM。
    let _watchdog = crate::watchdog::enter();
    let _focus = loc
        .as_ref()
        .map(|l| crate::identity::FocusGuard::enter(&l.element))
        .transpose()?;
    let focused = match &loc {
        Some(l) => Some(l.window_title.clone()),
        None => prepare_keyboard(app)?,
    };
    // 输入占用锁(doc 09 §6.2):护栏之后、注入之前取得,覆盖整个按键序列
    let _anchor = crate::feedback::KeyboardAnchor::capture()?;
    let mut action = crate::feedback::prepare(
        "press",
        crate::feedback::keyboard(false, false),
        actl_core::activity::ActionTarget {
            window: focused.clone(),
            ..Default::default()
        },
    )?;
    if let Some(title) = &focused {
        crate::feedback::check_foreground(title)?;
    }
    crate::feedback::check_keyboard_anchor()?;
    action.executing();
    kbd::send_key_spec(spec)?;
    action.delivered();
    // Release 在区内(返回值仅标题字符串,无 COM 出域)。
    drop(loc);
    Ok(focused)
}

/// key-down/key-up:与 press 相同的护栏链,但只发半边事件(见 kbd::send_key_partial)。
pub fn press_half(spec: &KeySpec, app: Option<&str>) -> Result<Option<String>, CtlError> {
    press_half_with_direction(spec, app, true)
}

pub fn press_half_with_direction(
    spec: &KeySpec,
    app: Option<&str>,
    down: bool,
) -> Result<Option<String>, CtlError> {
    let _lock = input::InputLock::acquire(timing().lock_wait_ms)?;
    let focused = prepare_keyboard(app)?;
    let _anchor = crate::feedback::KeyboardAnchor::capture()?;
    // 半事件方向由调用方决定;此函数不持锁跨进程(key-up 是另一进程,锁不横跨)
    let mut action = crate::feedback::prepare(
        if down { "key-down" } else { "key-up" },
        crate::feedback::keyboard(false, false),
        actl_core::activity::ActionTarget {
            window: focused.clone(),
            ..Default::default()
        },
    )?;
    if let Some(title) = &focused {
        crate::feedback::check_foreground(title)?;
    }
    crate::feedback::check_keyboard_anchor()?;
    action.executing();
    kbd::send_key_partial(spec, down)?;
    action.delivered();
    Ok(focused)
}

/// 键盘注入的前置链:置前台 → 元素级聚焦 → 物理前台护栏(verify-then-inject)。
fn prepare_keyboard(app: Option<&str>) -> Result<Option<String>, CtlError> {
    Ok(match app {
        Some(pattern) => {
            let title = crate::window::focus_window(pattern)?;
            std::thread::sleep(std::time::Duration::from_millis(timing().press_focus_ms));
            // 元素聚焦是异步请求且存在竞态(实测固定延时忽好忽坏):
            // 反复 SetFocus 并验证 UIA 焦点元素真的变为可编辑角色,最多 3 轮
            ensure_element_focus(pattern)?;
            // 护栏:物理前台必须是目标窗口,否则注入会打进别处(已发生过真实事故);
            // 沉降轮询容忍激活过渡瞬态,真抢焦仍拒
            let fg = kbd::foreground_settles_to(&title);
            if fg != title {
                return Err(actl_core::handoff::foreground_error(&title, &fg));
            }
            Some(title)
        }
        None => None,
    })
}

/// 反复对窗口内可编辑元素 SetFocus,直到**物理**键盘焦点的根窗口是目标。
/// 判据用 GetGUIThreadInfo 物理层而非 UIA focused element:后者在 WinUI 上
/// 实测会谎报(物理层 RichEditD2DPT 已聚焦时仍报别窗口编辑框,导致成批误拒绝
/// ——战记"信源必须用可靠层"的又一次实例)。重试耗尽未就绪 → 放行,由
/// verify-then-inject 物理前台护栏做最终裁决(它才是注入前的权威闸门)。
fn keyboard_focus_matches(pattern: &str, hwnd: isize, title: &str) -> bool {
    if let Some(raw) = pattern.strip_prefix("hwnd:") {
        crate::window::parse_hwnd(raw).is_ok_and(|expected| expected == hwnd)
    } else {
        title.contains(pattern)
    }
}

fn ensure_element_focus(pattern: &str) -> Result<(), CtlError> {
    // 前置免扰:物理键盘焦点已落在目标窗口时直接放行——多 Edit 应用
    // (Excel:首页搜索框/名称框/编辑栏)里"找首个 Edit 强行 SetFocus"会把
    // 已正确的焦点搅到搜索框,后续按键全被吞(Office 实测:ctrl+s/f12 失效)
    if kbd::focused_root_window()
        .map(|(hwnd, title)| keyboard_focus_matches(pattern, hwnd, &title))
        .unwrap_or(false)
    {
        return Ok(());
    }
    for _ in 0..timing().focus_retries {
        crate::feedback::check_stop()?;
        if let Some(edit) = find_editable_element(pattern) {
            crate::feedback::check_stop()?;
            let _ = edit.set_focus();
        }
        std::thread::sleep(std::time::Duration::from_millis(timing().poll_ms));
        if kbd::focused_root_window()
            .map(|(hwnd, title)| keyboard_focus_matches(pattern, hwnd, &title))
            .unwrap_or(false)
        {
            return Ok(());
        }
    }
    Ok(())
}

/// 在标题匹配的窗口内找首个 Document/Edit(元素级键盘焦点的落点)。
fn find_editable_element(pattern: &str) -> Option<UIElement> {
    let auto = UIAutomation::new().ok()?;
    let walker = auto.create_tree_walker().ok()?;
    let win = find_window(&auto, &walker, pattern).ok()?;
    fn dfs(walker: &UITreeWalker, elem: &UIElement, depth: u32) -> Option<UIElement> {
        if depth > 12 {
            return None;
        }
        let role = format!("{:?}", elem.get_control_type().ok()?);
        if role == "Document" || role == "Edit" {
            return Some(elem.clone());
        }
        let mut child = walker.get_first_child(elem).ok();
        while let Some(c) = child {
            if let Some(hit) = dfs(walker, &c, depth + 1) {
                return Some(hit);
            }
            child = walker.get_next_sibling(&c).ok();
        }
        None
    }
    dfs(&walker, &win, 0)
}

/// set-value:UIValue pattern 直写,不经键盘(与 type 的分工见 06 §3.6)。
/// 宿主容器探测(docs/83 Phase 2):目标是 ComboBox 子 Edit 时,直写子 Edit
/// 不一定被 ComboBox 采纳(Win32 需焦点离开提交)——结果上报 host_control
/// 信号,agent 据此在值未生效时 dispatch `press tab` 或改 `select`。
/// 两次 COM 往返,探测失败静默降级 None(不阻断写结果——信号是建议非判定)。
fn host_combo(element: &UIElement) -> Option<&'static str> {
    let auto = UIAutomation::new().ok()?;
    let walker = auto.get_raw_view_walker().ok()?;
    let parent = crate::observation::parent(&walker, element).ok()??;
    let is_combo = matches!(
        format!("{:?}", parent.get_control_type().ok()?),
        s if s.contains("ComboBox")
    );
    is_combo.then_some("ComboBox")
}

pub fn set_value(
    app: Option<&str>,
    target: &Target,
    value: &str,
    near: Option<&str>,
    verify_value: Option<&str>,
) -> Result<InputResult, CtlError> {
    let loc = locate(app, target, near)?;
    // Value pattern 调用同进 UIA 看门狗(click pattern 派发同理由)。
    // 2026-10-06 增补:单出口 + 显式 drop,Release 留在区内(见 into_info 契约)。
    let _watchdog = crate::watchdog::enter();
    let result = (|| {
        // 双 pattern 分派(2026-10-14 Slider 轮):Value 失败时落
        // RangeValue——Slider/进度条类控件暴露 RangeValue 而非 Value
        // (交互角色白名单在册但此前无写通道,文档矩阵核对发现的缺口)。
        if loc.element.get_pattern::<UIValuePattern>().is_err() {
            return set_value_range(&loc, target, value, verify_value);
        }
        crate::feedback::semantic("set-value", &loc.element, &loc.window_title, || {
            loc.element
                .get_pattern::<UIValuePattern>()
                .map_err(internal)?
                .set_value(value)
                .map_err(internal)
        })?;
        // 可选读回核验与 type --verify-value 同通道(input_verify):同实例身份
        // 复核 + 2s 轮询 + 换行折叠;读回失败/不符都诚实报错,绝不重放写入。
        // 读回恒空的 provider 背书对话框(如系统另存文件名 Edit)会如实失败——
        // 那类目标走 type --verify-value(2026-10-12 Zotero 导出轮实证)。
        if let Some(expected) = verify_value {
            let identity = crate::identity::identity(&loc.element);
            crate::input_verify::verify_value(
                &loc.element,
                &identity,
                Some(expected),
                value.chars().count(),
            )?;
        }
        let mut result = InputResult::from(&loc);
        // 宿主容器探测(直系 parent):ComboBox 下挂子 Edit 是 Win32 传统应用
        // 与 web select 的共同形态,两次 COM 往返换一个"值未生效去哪查"的
        // 信号(docs/83 Phase 2);walker 失败静默降级 None,不阻断写结果。
        if let Some(host) = host_combo(&loc.element) {
            result.host_control = Some(host);
        }
        Ok(result)
    })();
    drop(loc);
    result
}

/// RangeValue 写入分支(Slider/进度条;2026-10-14 Slider 轮)。数值语义:
/// 字符串解析 f64,非数值 PROTOCOL(参数层错误);只读控件 NOT_ACTIONABLE
/// (如实,绝不猜可以写);越界钳到 [minimum,maximum](UIA SetValue 官方
/// 语义即钳制,提前报出实际写入值);写后自带 2s 轮询读回(滑块设值常带
/// 动画,首读可能未到位),verify 语义=精确 f64 比对,step 粒度场景
/// (SetValue(52) 落 step=5 网格变 50)如实报 mismatch 附 actual,agent
/// 自判。envelope 带值域元数据 {value,minimum,maximum} 供判读。
fn set_value_range(
    loc: &Located,
    target: &Target,
    value: &str,
    verify_value: Option<&str>,
) -> Result<InputResult, CtlError> {
    use uiautomation::patterns::UIRangeValuePattern;
    let Ok(pattern) = loc.element.get_pattern::<UIRangeValuePattern>() else {
        return Err(CtlError::new(
            ErrorCode::NotActionable,
            format!(
                "{} ({}) exposes neither Value nor RangeValue pattern; try `type` (keyboard path) instead",
                target.describe(),
                loc.role
            ),
        ));
    };
    let number: f64 = value.trim().parse().map_err(|_| {
        CtlError::protocol(format!(
            "RangeValue targets take a number, got {value:?} (Slider/progress semantics)"
        ))
    })?;
    if pattern.is_readonly().unwrap_or(false) {
        return Err(CtlError::new(
            ErrorCode::NotActionable,
            format!("{} is read-only (RangeValue.IsReadOnly)", target.describe()),
        ));
    }
    let minimum = pattern.get_minimum().unwrap_or(0.0);
    let maximum = pattern.get_maximum().unwrap_or(100.0);
    let clamped = number.clamp(minimum, maximum);
    crate::feedback::semantic("set-value", &loc.element, &loc.window_title, || {
        pattern.set_value(clamped).map_err(internal)
    })?;
    // 写后读回(自带轮询,不复用 input_verify 的 Value/Text 通道——Slider
    // 不暴露那些 pattern);expected 与 actual 都是 f64 精确比对
    if let Some(expected) = verify_value {
        let expected: f64 = expected.trim().parse().map_err(|_| {
            CtlError::protocol(format!(
                "--verify-value for RangeValue must be a number, got {expected:?}"
            ))
        })?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2000);
        loop {
            crate::feedback::check_stop()?;
            let actual = pattern.get_value().map_err(internal)?;
            if actual == expected {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return Err(CtlError::with_evidence(
                    ErrorCode::AssertionFailed,
                    "RangeValue readback did not match within 2000ms; the step grid may have snapped the value — inspect expected/actual",
                    serde_json::json!({
                        "readback": "mismatch",
                        "expected": expected,
                        "actual": actual,
                        "minimum": minimum,
                        "maximum": maximum,
                    }),
                ));
            }
            std::thread::sleep(std::time::Duration::from_millis(
                crate::timing().fast_poll_ms,
            ));
        }
    }
    let actual = pattern.get_value().unwrap_or(clamped);
    let mut result = InputResult::from(loc);
    result.range = Some(serde_json::json!({
        "value": actual,
        "minimum": minimum,
        "maximum": maximum,
    }));
    Ok(result)
}

/// select:在容器内按选项名选中一项(SelectionItem pattern;06 §3.6 与
/// set-value 的分工——离散选项 vs 文本值)。选项匹配:精确 Name,落空后
/// 子串兜底(与定位链 L1/L2 同哲学);多命中 → AMBIGUOUS(如实上报)。
pub fn select_option(
    app: Option<&str>,
    container: &Target,
    option: &str,
    near: Option<&str>,
) -> Result<(crate::locate::ResolvedInfo, String, &'static str), CtlError> {
    let loc = locate(app, container, near)?;
    // 选项匹配的子树扫描与 SelectionItem 调用进看门狗;命中列表的元素
    // 与 loc 的 Release 都须在区内完成(闭包内析构,见 into_info 契约)。
    let _watchdog = crate::watchdog::enter();
    let outcome = (|| {
        let hits = selection_items_under(&loc.element, option, false);
        let (items, level) = if hits.len() == 1 {
            (hits, "exact-name")
        } else if hits.is_empty() {
            let fuzzy = selection_items_under(&loc.element, option, true);
            if !fuzzy.is_empty() {
                (fuzzy, "substring-name")
            } else {
                // 自动 Expand 重试(2026-10-14 select 轮,docs/83 Phase 2 遗项):
                // 下拉选项未物化(ComboBox 收起态,Win32/Chromium 同形态)时子树
                // 扫描恒 0——此前直接 NOT_FOUND,agent 得手动 click 展开+重 select
                // 两步(VMware 硬件页 CPU 下拉实证)。容器支持 ExpandCollapse 就
                // 展开一次、沉降、重扫;仍空手才报 NOT_FOUND(附 expanded_retried
                // 证据,agent 可知"展开后仍无此项"≠"没展开")。展开动作走语义
                // feedback(同 click 的 expand-collapse 路径,零键鼠注入)。
                let expanded = expand_container_once(&loc.element)?;
                if !expanded {
                    return Err(CtlError::with_evidence(
                        ErrorCode::NotFound,
                        format!(
                            "no selectable item named {option:?} under {} (exact and substring)",
                            container.describe()
                        ),
                        // 形态证据(真机实证 2026-10-14):Win32 原生 ComboBox(系统
                        // 公共对话框,如另存为编码下拉)不暴露 ExpandCollapse——语义
                        // 展开结构性不可用;agent 判读后走物理通道(press f4/alt+down
                        // 展开后重试,或 click --physical)。与"展开过仍无此项"的
                        // expanded_retried 区分,不留空证据
                        serde_json::json!({ "expand_unsupported": true }),
                    ));
                }
                // 沉降 2×settle(真机实证 2026-10-14:Chromium 下拉展开动画期间
                // 1×settle(250ms) 偶发重扫 0 命中→误报 NOT_FOUND;翻倍消竞态,
                // 再加一次"空则再等再扫"的软重试兜住慢动画)
                std::thread::sleep(std::time::Duration::from_millis(
                    crate::timing().settle_ms.saturating_mul(2),
                ));
                let mut retry = selection_items_under(&loc.element, option, false);
                if retry.is_empty() {
                    std::thread::sleep(std::time::Duration::from_millis(crate::timing().settle_ms));
                    retry = selection_items_under(&loc.element, option, false);
                }
                if retry.len() == 1 {
                    (retry, "exact-name")
                } else if retry.is_empty() {
                    let fuzzy_retry = selection_items_under(&loc.element, option, true);
                    if fuzzy_retry.len() == 1 {
                        (fuzzy_retry, "substring-name")
                    } else {
                        return Err(CtlError::with_evidence(
                            ErrorCode::NotFound,
                            format!(
                                "no selectable item named {option:?} under {} (exact and substring; expanded the collapsed container and re-scan still found none)",
                                container.describe()
                            ),
                            serde_json::json!({ "expanded_retried": true }),
                        ));
                    }
                } else {
                    // 展开后多命中:落回主路径的 AMBIGUOUS 判定(共用证据面)
                    (retry, "exact-name")
                }
            }
        } else {
            (hits, "exact-name")
        };
        if items.len() > 1 {
            let names: Vec<String> = items
                .iter()
                .filter_map(|e| e.get_name().ok())
                .take(5)
                .collect();
            return Err(CtlError::with_evidence(
                ErrorCode::Ambiguous,
                format!("{option:?} matches {} selectable items", items.len()),
                serde_json::json!({ "candidates": names }),
            ));
        }
        let item = &items[0];
        let name = item.get_name().unwrap_or_default();
        crate::feedback::semantic("select", item, &loc.window_title, || {
            item.get_pattern::<UISelectionItemPattern>()
                .map_err(|_| {
                    CtlError::new(
                        ErrorCode::NotActionable,
                        format!("{name:?} exposes no SelectionItem pattern"),
                    )
                })?
                .select()
                .map_err(internal)
        })?;
        Ok((name, level))
    })();
    let info = loc.into_info();
    outcome.map(|(name, level)| (info, name, level))
}

/// 容器子树内收集支持 SelectionItem 且名字匹配的元素。
/// select 的容器展开 helper(2026-10-14 select 轮):容器支持 ExpandCollapse
/// 且当前收起时语义展开一次;已展开/不支持返回 false(不重复展开,幂等)。
/// 走 feedback::semantic(预告/急停/身份复核与 click 的 expand 同款)。
fn expand_container_once(elem: &UIElement) -> Result<bool, CtlError> {
    let Ok(pattern) = elem.get_pattern::<UIExpandCollapsePattern>() else {
        return Ok(false);
    };
    let state = pattern.get_state().map_err(internal)?;
    if matches!(state, uiautomation::types::ExpandCollapseState::Expanded) {
        return Ok(false);
    }
    crate::feedback::semantic(
        "select-auto-expand",
        elem,
        &elem.get_name().unwrap_or_default(),
        || pattern.expand().map_err(internal),
    )?;
    Ok(true)
}

fn selection_items_under(elem: &UIElement, option: &str, substring: bool) -> Vec<UIElement> {
    let auto = match UIAutomation::new() {
        Ok(a) => a,
        Err(_) => return Vec::new(),
    };
    let walker = match auto.create_tree_walker() {
        Ok(w) => w,
        Err(_) => return Vec::new(),
    };
    fn dfs(
        walker: &UITreeWalker,
        elem: &UIElement,
        option: &str,
        substring: bool,
        out: &mut Vec<UIElement>,
    ) {
        use uiautomation::patterns::UISelectionItemPattern;
        if out.len() >= 32 {
            return;
        }
        if let Ok(name) = elem.get_name() {
            // 子串回退匹配大小写不敏感(2026-10-14 select 轮真机实证:"guang"
            // 匹配不上 "Guangzhou")——对齐 UI 惯例(Win32 CB_SELECTSTRING 同款):
            // 选项名是显示文本不是标识符,用户口径的"含这个词"不看大小写;
            // 精确匹配保持 case-sensitive(选项名即所选即所得)
            let hit = if substring {
                name.to_lowercase().contains(&option.to_lowercase())
            } else {
                name == option
            };
            if hit && elem.get_pattern::<UISelectionItemPattern>().is_ok() {
                out.push(elem.clone());
            }
        }
        let mut child = walker.get_first_child(elem).ok();
        while let Some(c) = child {
            dfs(walker, &c, option, substring, out);
            child = walker.get_next_sibling(&c).ok();
        }
    }
    let mut out = Vec::new();
    dfs(&walker, elem, option, substring, &mut out);
    out
}

/// toggle:翻转 Toggle 状态并上报翻转后状态(与 click 的分工:toggle 无点击
/// 副作用、可读状态;复选框/开关的语义动作)。
pub fn toggle_element(
    app: Option<&str>,
    target: &Target,
    near: Option<&str>,
) -> Result<(crate::locate::ResolvedInfo, String), CtlError> {
    let loc = locate(app, target, near)?;
    // Toggle pattern 调用与状态读进看门狗;Release 在区内(见 into_info 契约)。
    let _watchdog = crate::watchdog::enter();
    let state = (|| {
        let pattern = loc.element.get_pattern::<UITogglePattern>().map_err(|_| {
            CtlError::new(
                ErrorCode::NotActionable,
                format!(
                    "{} ({}) exposes no Toggle pattern; `click` dispatches toggle semantics for checkboxes",
                    target.describe(),
                    loc.role
                ),
            )
        })?;
        crate::feedback::semantic("toggle", &loc.element, &loc.window_title, || {
            loc.element
                .get_pattern::<UITogglePattern>()
                .map_err(internal)?
                .toggle()
                .map_err(internal)
        })?;
        Ok(pattern
            .get_toggle_state()
            .map(|s| format!("{s:?}"))
            .unwrap_or_else(|_| "unknown".into()))
    })();
    let info = loc.into_info();
    state.map(|state| (info, state))
}

/// paste:ctrl+v 注入到目标窗口的**当前焦点/选中处**(pack 路线的关键原语:
/// Excel 选中格、文件管理器选中项、重命名框等"无元素"落点)。护栏链与 press
/// 相同,但**刻意不做元素级聚焦**——SetFocus 会移动选中,违背本命令语义;
/// 只做窗口前置 + 物理前台护栏 + 输入锁。剪贴板内容只读不写(消费方)。
pub fn paste(app: &str) -> Result<String, CtlError> {
    use actl_core::keys::Key;
    let _lock = input::InputLock::acquire(timing().lock_wait_ms)?;
    let title = focus_window(app)?;
    std::thread::sleep(std::time::Duration::from_millis(timing().press_focus_ms));
    let fg = kbd::foreground_settles_to(&title);
    if fg != title {
        return Err(actl_core::handoff::foreground_error(&title, &fg));
    }
    let _anchor = crate::feedback::KeyboardAnchor::capture()?;
    let mut action = crate::feedback::prepare(
        "paste",
        crate::feedback::keyboard(true, false),
        actl_core::activity::ActionTarget {
            window: Some(title.clone()),
            ..Default::default()
        },
    )?;
    crate::feedback::check_foreground(&title)?;
    crate::feedback::check_keyboard_anchor()?;
    action.executing();
    kbd::send_key_spec(&KeySpec {
        modifiers: vec!["ctrl".into()],
        keys: vec![Key::Char('v')],
    })?;
    action.delivered();
    Ok(title)
}

#[cfg(test)]
mod focus_tests {
    use super::keyboard_focus_matches;

    #[test]
    fn hwnd_focus_preserves_the_selected_field() {
        assert!(keyboard_focus_matches("hwnd:123", 123, "Zotero"));
        assert!(keyboard_focus_matches("hwnd:0x7b", 123, "Zotero"));
        assert!(!keyboard_focus_matches("hwnd:123", 456, "Zotero"));
        assert!(!keyboard_focus_matches("hwnd:invalid", 123, "hwnd:invalid"));
        assert!(keyboard_focus_matches("Zotero", 123, "My Library - Zotero"));
        assert!(!keyboard_focus_matches("Other", 123, "Zotero"));
    }
}
