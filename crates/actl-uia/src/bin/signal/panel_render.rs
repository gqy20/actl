//! 出卡面板的 D2D 自绘渲染器(2026-11-21 用户反馈"面板与横条质感差别很大"):
//! 横条是 Direct2D+DirectWrite 自绘圆角浮层,面板原为 GDI 控件——渲染代差
//! 导致质感断层。本模块把面板迁到横条同款管线:WS_EX_LAYERED 窗口 +
//! D2D 软件渲染到 BGRA WIC 位图 + UpdateLayeredWindow 呈现(paint.rs 同款)。
//! 交互从子控件改为命中测试(按钮矩形与绘制共用同一 geometry,单测钉住)。
//!
//! 信息骨架(docs/06 §7.5.5):主问句 → 权限清单 → 风险行(琥珀,条件) →
//! 按钮行;身份行/展开上下文为条件块——存在才占位,高度随内容收缩。

use windows::Win32::Graphics::Direct2D::Common::*;

use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::*;
use windows::core::{BOOL, PCWSTR, Result, w};

use super::paint;

/// 面板 DIP 宽度(与横条像素换算共用 paint::pixels)。
pub(super) const WIDTH: f32 = 540.0;
/// 内容左缘/右缘(按钮区右缘 = WIDTH - 24)。
const MARGIN_X: f32 = 24.0;

/// 主题色(panel.rs GDI 面板同值——迁移后仅渲染引擎变化,色彩语言不变)。
const BACKGROUND: u32 = 0xF7F0E4;
const SURFACE: u32 = 0xEFE4D2;
const TEXT: u32 = 0x1A2942;
const MUTED: u32 = 0x6E6B67;
/// 风险行琥珀(与横条警示/详情窗警示同源,panel.rs 101 的既有先例)。
const WARN: u32 = 0xEDB88F;
/// 主按钮浅蓝实心(hover/pressed 色阶沿用 WM_DRAWITEM 既有三元组)。
const GRANT_BG: u32 = 0x9EC2D8;
const GRANT_BG_HOVER: u32 = 0xB7D4E6;
const GRANT_BG_PRESSED: u32 = 0x8FB4CC;
const GRANT_FG: u32 = 0x18242C;
/// 幽灵描边按钮(次级)。
const GHOST_BORDER: u32 = 0x4A4F55;
const GHOST_BG_HOVER: u32 = 0x2E3236;

/// 命中目标:与按钮绘制矩形一一对应(单测钉住互斥与边界)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Hit {
    /// 详细信息(展开/收起上下文)
    Details,
    /// 这次先不用(decide(false))
    Decline,
    /// 允许(decide(true))
    Grant,
    /// 右上角 ×(decide(false))
    Close,
}

/// 面板绘制输入(build_panel 组装,状态变化时更新并重绘)。
#[derive(Clone, Debug)]
pub(super) struct PanelView {
    /// 身份行("任务：<名>");None = 整行隐藏(主问句已说明请求性质)。
    pub identity: Option<String>,
    /// 权限清单(▪ 逐项,TeamViewer 模式)。
    pub items: Vec<String>,
    /// 词法危险闸命中 → 显示琥珀风险行。
    pub warn: bool,
    pub grant_label: String,
    pub decline_label: String,
    /// 展开态上下文行(任务编号/目标原文/让行说明——技术细节归展开层)。
    pub context_lines: Vec<String>,
    pub expanded: bool,
}

type Rect = (f32, f32, f32, f32);

/// 面板几何(DIP):绘制与命中测试共用同一份,单测钉住按钮互斥不重叠。
pub(super) struct PanelLayout {
    pub identity: Option<Rect>,
    pub question: Rect,
    pub items: Vec<Rect>,
    pub warn: Option<Rect>,
    pub context: Option<Rect>,
    pub details: Rect,
    pub decline: Rect,
    pub grant: Rect,
    pub close: Rect,
    pub height: f32,
}

/// 游标式布局:条件块存在才占位——高度随内容收缩(docs/06 §7.5.5)。
pub(super) fn metrics(view: &PanelView) -> PanelLayout {
    let mut y = 18.0;
    let identity = view.identity.as_ref().map(|_| {
        let r = (MARGIN_X, y, WIDTH - MARGIN_X * 2.0, 16.0);
        y += 16.0 + 12.0;
        r
    });
    let question = (MARGIN_X, y, WIDTH - MARGIN_X * 2.0, 28.0);
    y += 28.0 + 12.0;
    let items: Vec<Rect> = view
        .items
        .iter()
        .enumerate()
        .map(|(i, _)| (MARGIN_X, y + i as f32 * 22.0, WIDTH - MARGIN_X * 2.0, 22.0))
        .collect();
    // 垂直节奏(统一设计值):组内显式间距 8(加行高内含留白 ≈12 视觉),
    // 动作区(按钮)前 14——亲密性:上下文块是清单的延伸层,贴清单、离按钮。
    y += view.items.len() as f32 * 22.0 + 8.0;
    let warn = if view.warn {
        let r = (MARGIN_X, y, WIDTH - MARGIN_X * 2.0, 22.0);
        y += 22.0;
        Some(r)
    } else {
        None
    };
    let context = if view.expanded {
        let h = view.context_lines.len() as f32 * 18.0 + 14.0;
        let r = (MARGIN_X, y, WIDTH - MARGIN_X * 2.0, h);
        y += h + 14.0;
        Some(r)
    } else {
        None
    };
    // 按钮行:主按钮(允许)右缘锚定;拒绝居中偏右;详情贴左。
    // 宽度按文字量收紧(用户反馈"框比文字大"):短词按钮 72,主按钮 84,
    // 高 34(Windows 常规按钮量级)。
    let button_y = y + 2.0;
    let grant = (WIDTH - MARGIN_X - 84.0, button_y, 84.0, 34.0);
    let decline = (grant.0 - 10.0 - 72.0, button_y, 72.0, 34.0);
    let details = (MARGIN_X, button_y, 72.0, 34.0);
    let close = (WIDTH - 44.0, 16.0, 32.0, 32.0);
    let height = button_y + 34.0 + 12.0; // 底部留白 12(用户反馈:距底部过远)
    PanelLayout {
        identity,
        question,
        items,
        warn,
        context,
        details,
        decline,
        grant,
        close,
        height,
    }
}

/// 命中测试(屏幕点击坐标,DIP)。
pub(super) fn hit_test(layout: &PanelLayout, x: f32, y: f32) -> Option<Hit> {
    let inside = |r: Rect| x >= r.0 && x <= r.0 + r.2 && y >= r.1 && y <= r.1 + r.3;
    if inside(layout.grant) {
        Some(Hit::Grant)
    } else if inside(layout.decline) {
        Some(Hit::Decline)
    } else if inside(layout.details) {
        Some(Hit::Details)
    } else if inside(layout.close) {
        Some(Hit::Close)
    } else {
        None
    }
}

fn utf16(text: &str) -> Vec<u16> {
    text.encode_utf16().collect::<Vec<_>>()
}

/// 面板三档字号 ×(拉丁/中文伴随)六份格式,进程内首用构建。
/// 横条 text_formats 固定 16 DIP 单档,面板需要 caption/body/title 分级。
struct PanelFormats {
    caption_l: IDWriteTextFormat,
    caption_c: IDWriteTextFormat,
    body_l: IDWriteTextFormat,
    body_c: IDWriteTextFormat,
    title_l: IDWriteTextFormat,
    title_c: IDWriteTextFormat,
    /// 按钮文字专用:水平居中(正文格式默认 leading——按钮内左对齐会让
    /// 短词偏在一侧,2026-11-21 用户真机反馈"详情偏左+框比文字大")。
    button_l: IDWriteTextFormat,
    button_c: IDWriteTextFormat,
}

unsafe fn format(write: &IDWriteFactory, latin: bool, size: f32) -> Result<IDWriteTextFormat> {
    // 家族选择与 paint.rs 同源(内嵌 Source Code Pro → 系统 → 回落);
    // 中文串由伴随字体承接(思源黑体/雅黑),DWrite 默认回落不可控。
    if latin {
        if let Some(embedded) = embedded_collection(write) {
            for family in [w!("Source Code Pro"), w!("Source Code Pro Medium")] {
                if family_present(&embedded, family) {
                    return make_format(write, family, Some(&embedded), size);
                }
            }
        }
        if let Some(system) = system_collection(write) {
            for family in [w!("Consolas"), w!("Segoe UI")] {
                if family_present(&system, family) {
                    return make_format(write, family, Some(&system), size);
                }
            }
        }
        return make_format(write, w!("Segoe UI"), None, size);
    }
    if let Some(system) = system_collection(write) {
        for family in [
            w!("Source Han Sans SC"),
            w!("Noto Sans CJK SC"),
            w!("Microsoft YaHei UI"),
            w!("Microsoft YaHei"),
        ] {
            if family_present(&system, family) {
                return make_format(write, family, Some(&system), size);
            }
        }
    }
    make_format(write, w!("Segoe UI"), None, size)
}

/// 居中对齐版格式(按钮文字)。其余与 make_format 同。
unsafe fn centered_format(
    write: &IDWriteFactory,
    latin: bool,
    size: f32,
) -> Result<IDWriteTextFormat> {
    let f = if latin {
        format(write, true, size)?
    } else {
        format(write, false, size)?
    };
    f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
    Ok(f)
}

unsafe fn make_format(
    write: &IDWriteFactory,
    family: PCWSTR,
    collection: Option<&IDWriteFontCollection>,
    size: f32,
) -> Result<IDWriteTextFormat> {
    let format = write.CreateTextFormat(
        family,
        collection,
        DWRITE_FONT_WEIGHT_MEDIUM,
        DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL,
        size,
        w!("zh-CN"),
    )?;
    format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
    format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
    Ok(format)
}

unsafe fn system_collection(write: &IDWriteFactory) -> Option<IDWriteFontCollection> {
    let mut collection = None;
    let _ = write.GetSystemFontCollection(&mut collection, false);
    collection
}

unsafe fn embedded_collection(write: &IDWriteFactory) -> Option<IDWriteFontCollection> {
    // 内嵌 Source Code Pro(与横条同款,assets/fonts,OFL)——DWrite 看不见
    // GDI 的 FR_PRIVATE 注册,走内存字体管线自建 FontCollection。
    super::paint::embedded_collection(write)
}

unsafe fn family_present(collection: &IDWriteFontCollection, family: PCWSTR) -> bool {
    let mut index = u32::MAX;
    let mut exists = BOOL::default();
    collection
        .FindFamilyName(family, &mut index, &mut exists)
        .is_ok()
        && exists.as_bool()
}

static FORMATS: std::sync::OnceLock<PanelFormats> = std::sync::OnceLock::new();

unsafe fn formats(write: &IDWriteFactory) -> Result<&'static PanelFormats> {
    if let Some(f) = FORMATS.get() {
        return Ok(f);
    }
    let f = PanelFormats {
        caption_l: format(write, true, 12.0)?,
        caption_c: format(write, false, 12.0)?,
        body_l: format(write, true, 14.0)?,
        body_c: format(write, false, 14.0)?,
        title_l: format(write, true, 20.0)?,
        title_c: format(write, false, 20.0)?,
        button_l: centered_format(write, true, 14.0)?,
        button_c: centered_format(write, false, 14.0)?,
    };
    let _ = FORMATS.set(f);
    Ok(FORMATS.get().unwrap())
}

fn has_cjk(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(
            c as u32,
            0x2E80..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF
                | 0x20000..=0x2FA1F
        )
    })
}

fn pick<'a>(
    latin: &'a IDWriteTextFormat,
    cjk: &'a IDWriteTextFormat,
    text: &str,
) -> &'a IDWriteTextFormat {
    if has_cjk(text) { cjk } else { latin }
}

/// D2D 软件渲染面板(返回 BGRA premultiplied 像素,present 经
/// paint::present_alpha → UpdateLayeredWindow)。
pub(super) unsafe fn raster_panel(
    view: &PanelView,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    dpi: u32,
) -> Result<Vec<u8>> {
    CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
    let _com = super::paint::ComScope;
    let wic: IWICImagingFactory =
        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let layout = metrics(view);
    let width = paint::pixels(WIDTH as i32, dpi) as u32;
    let height = paint::pixels(layout.height as i32, dpi) as u32;
    let bitmap = wic.CreateBitmap(
        width,
        height,
        &GUID_WICPixelFormat32bppPBGRA,
        WICBitmapCacheOnLoad,
    )?;
    let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
    let target = factory.CreateWicBitmapRenderTarget(
        &bitmap,
        &D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: dpi as f32,
            dpiY: dpi as f32,
            ..Default::default()
        },
    )?;
    let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
    let formats = formats(&write)?;
    let brush = target.CreateSolidColorBrush(&paint::color(BACKGROUND), None)?;
    target.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
    target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    target.BeginDraw();
    target.Clear(Some(&D2D1_COLOR_F::default()));

    let w = WIDTH;
    // 背景 + 描边(横条同款圆角 10/内描边 9.5)
    brush.SetColor(&paint::color(BACKGROUND));
    target.FillRoundedRectangle(&paint::rounded(0., 0., w, layout.height, 10.), &brush);
    brush.SetColor(&paint::color(GHOST_BORDER));
    target.DrawRoundedRectangle(
        &paint::rounded(0.5, 0.5, w - 1., layout.height - 1., 9.5),
        &brush,
        1.,
        None,
    );

    let draw_text = |target: &ID2D1RenderTarget,
                     brush: &ID2D1SolidColorBrush,
                     text: &str,
                     rect: Rect,
                     format: &IDWriteTextFormat| {
        target.DrawText(
            &utf16(text),
            format,
            &paint::rect(rect.0, rect.1, rect.2, rect.3),
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    };

    if let (Some(rect), Some(text)) = (&layout.identity, view.identity.as_ref()) {
        brush.SetColor(&paint::color(MUTED));
        draw_text(
            &target,
            &brush,
            text,
            *rect,
            pick(&formats.caption_l, &formats.caption_c, text),
        );
    }
    brush.SetColor(&paint::color(TEXT));
    draw_text(
        &target,
        &brush,
        view.question(),
        layout.question,
        pick(&formats.title_l, &formats.title_c, view.question()),
    );
    // 清单悬挂缩进:▪ 挂在左缘外(MARGIN_X-10),文字主体与问句/按钮共用
    // 左缘 24——共同左缘锚点是"对齐感"的来源(用户真机反馈,像素实测
    // 清单主体 41 vs 问句 24 的差值就是 "▪ " 前缀混进文字的缩进)。
    for (rect, text) in layout.items.iter().zip(&view.items) {
        let (ix, iy, iw, ih) = *rect;
        brush.SetColor(&paint::color(TEXT));
        target.DrawText(
            &utf16("▪"),
            pick(&formats.body_l, &formats.body_c, "▪"),
            &paint::rect(ix - 10.0, iy, 12.0, ih),
            &brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
        draw_text(
            &target,
            &brush,
            text,
            (ix, iy, iw, ih),
            pick(&formats.body_l, &formats.body_c, text),
        );
    }
    if let (Some(rect), Some(text)) = (&layout.warn, &view.warn_text()) {
        brush.SetColor(&paint::color(WARN));
        draw_text(
            &target,
            &brush,
            text,
            *rect,
            pick(&formats.body_l, &formats.body_c, text),
        );
    }
    if let Some(rect) = &layout.context {
        // 展开态上下文块:SURFACE 圆角 + 逐行小字(任务编号/目标/让行)。
        // (此前条件 is_empty().then_some() 逻辑写反——非空清单反而不画,
        // 展开态只有占位空白,2026-11-21 展开态截图实证。)
        // 展开态上下文块:SURFACE 圆角 + 逐行小字(任务编号/目标/让行)
        // 块底衬:背景凸出左缘 12,块内文字与主面板文字共用左缘 24——
        // 全面板共同左缘锚点(悬挂 ▪ 同款策略)。
        brush.SetColor(&paint::color(SURFACE));
        target.FillRoundedRectangle(
            &paint::rounded(rect.0 - 12.0, rect.1, rect.2 + 24.0, rect.3, 8.),
            &brush,
        );
        for (i, line) in view.context_lines.iter().enumerate() {
            brush.SetColor(&paint::color(MUTED));
            draw_text(
                &target,
                &brush,
                line,
                (rect.0, rect.1 + 8.0 + i as f32 * 18.0, rect.2, 18.0),
                pick(&formats.caption_l, &formats.caption_c, line),
            );
        }
    }

    // 按钮行:主按钮浅蓝实心(允许) / 幽灵描边(拒绝、详情);hover/pressed
    // 色阶沿用 WM_DRAWITEM 既有三元组。
    // 详情按钮随展开态切换语义:展开后是"收起"。
    let details_label = if view.expanded { "收起" } else { "详情" };
    let buttons = [
        (Hit::Grant, layout.grant, view.grant_label.as_str()),
        (Hit::Decline, layout.decline, view.decline_label.as_str()),
        (Hit::Details, layout.details, details_label),
    ];
    for (hit, rect, text) in buttons {
        let hovered = hover == Some(hit);
        let is_pressed = pressed == Some(hit);
        let (bg, fg, border) = if hit == Hit::Grant {
            if is_pressed {
                (GRANT_BG_PRESSED, GRANT_FG, GRANT_BG_PRESSED)
            } else if hovered {
                (GRANT_BG_HOVER, GRANT_FG, GRANT_BG_HOVER)
            } else {
                (GRANT_BG, GRANT_FG, GRANT_BG)
            }
        } else if is_pressed {
            (0x26292C, TEXT, 0x565C63)
        } else if hovered {
            (GHOST_BG_HOVER, TEXT, 0x565C63)
        } else {
            (BACKGROUND, TEXT, GHOST_BORDER)
        };
        brush.SetColor(&paint::color(bg));
        target.FillRoundedRectangle(&paint::rounded(rect.0, rect.1, rect.2, rect.3, 8.), &brush);
        if border != bg {
            brush.SetColor(&paint::color(border));
            target.DrawRoundedRectangle(
                &paint::rounded(rect.0 + 0.5, rect.1 + 0.5, rect.2 - 1., rect.3 - 1., 8.),
                &brush,
                1.,
                None,
            );
        }
        brush.SetColor(&paint::color(fg));
        let fmt = pick(&formats.button_l, &formats.button_c, text);
        draw_text(&target, &brush, text, rect, fmt);
    }

    // 右上角 ×(关闭):hover 圆底式——默认淡灰线条融入底色,悬停时圆底
    // 浮现 + 线条提亮(Notion/Arc 关闭钮模式)。视觉小、命中区 32 DIP 不变
    // (触达面积与视觉分离是关闭钮惯例)。
    let (cx, cy) = (layout.close.0 + 16.0, layout.close.1 + 16.0);
    let hovered = hover == Some(Hit::Close);
    if hovered {
        brush.SetColor(&paint::color(GHOST_BG_HOVER));
        target.FillRoundedRectangle(
            &paint::rounded(cx - 14.0, cy - 14.0, 28.0, 28.0, 14.0),
            &brush,
        );
    }
    brush.SetColor(&paint::color(if hovered { TEXT } else { MUTED }));
    let half = 4.5;
    let point = |x: f32, y: f32| {
        let mut p = D2D1_BEZIER_SEGMENT::default().point1;
        p.X = x;
        p.Y = y;
        p
    };
    let line = |x1: f32, y1: f32, x2: f32, y2: f32| {
        target.DrawLine(point(x1, y1), point(x2, y2), &brush, 1.5, None);
    };
    line(cx - half, cy - half, cx + half + 0.8, cy + half + 0.8);
    line(cx - half, cy + half, cx + half + 0.8, cy - half - 1.);

    target.EndDraw(None, None)?;
    let mut data = vec![0u8; width as usize * height as usize * 4];
    bitmap.CopyPixels(std::ptr::null(), width * 4, &mut data)?;
    Ok(data)
}

/// 渲染并呈现在 layered 窗口上(状态变化时的唯一重绘入口)。
pub(super) unsafe fn present_panel(
    hwnd: windows::Win32::Foundation::HWND,
    view: &PanelView,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    dpi: u32,
) {
    match raster_panel(view, hover, pressed, dpi) {
        Ok(data) => {
            let layout = metrics(view);
            let _ = paint::present_alpha(hwnd, &data, dpi, WIDTH as i32, layout.height as i32, 255);
        }
        Err(e) => eprintln!("INTERNAL: panel render failed: {e}"),
    }
}

impl PanelView {
    pub(super) fn question(&self) -> &'static str {
        "允许此流程操作你的桌面吗？"
    }

    pub(super) fn warn_text(&self) -> Option<String> {
        self.warn
            .then(|| "⚠ 包含不可逆操作（删除/发送类）".to_owned())
    }
}
