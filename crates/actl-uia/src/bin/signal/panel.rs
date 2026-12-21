//! Shared native panel styling. Buttons retain their native roles and keyboard behavior.
use super::paint;
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        UI::{Controls::*, HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
    },
    core::{BOOL, PCWSTR, w},
};

const BACKGROUND: u32 = 0xF7F0E4;
const SURFACE: u32 = 0xEFE4D2;
const TEXT: u32 = 0x1A2942;
const MUTED: u32 = 0x6E6B67;
fn rgb(value: u32) -> COLORREF {
    COLORREF(((value & 255) << 16) | (value & 0xFF00) | (value >> 16))
}
struct Fonts {
    body: HFONT,
    title: HFONT,
    caption: HFONT,
    result: HFONT,
}
impl Drop for Fonts {
    fn drop(&mut self) {
        unsafe {
            for font in [self.body, self.title, self.caption, self.result] {
                let _ = DeleteObject(font.into());
            }
        }
    }
}
pub unsafe fn release(hwnd: HWND) {
    let old = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
    if old != 0 {
        drop(Box::from_raw(old as *mut Fonts));
    }
}
/// GDI 无法在单次绘制里混排两种字体:原生对话框以中文文案为主,整套使用思源黑体
/// (拉丁/数字由其内置 Source 风格拉丁字形承接);Source Code Pro 只用于 D2D
/// 覆盖层(paint.rs)。GDI 对不存在的族名会静默替换成宋体,故每档给候选链并用
/// GetTextFaceW 校验实际解析结果(英文名或本地化名命中即采用),失败换下一个。
/// 思源黑体 Bold 在本机注册表有登记但 GDI 实测解析失败(回落宋体),标题链
/// 备 Heavy/Medium 兜底;修复安装后自动优选 Bold。
const BODY_FACES: &[(PCWSTR, PCWSTR)] = &[
    (w!("Source Han Sans SC Medium"), w!("思源黑体 Medium")),
    (w!("Microsoft YaHei UI"), w!("Microsoft YaHei UI")),
    (w!("Segoe UI"), w!("Segoe UI")),
];
const TITLE_FACES: &[(PCWSTR, PCWSTR)] = &[
    (w!("Source Han Sans SC Bold"), w!("思源黑体 Bold")),
    (w!("Source Han Sans SC Heavy"), w!("思源黑体 Heavy")),
    (w!("Source Han Sans SC Medium"), w!("思源黑体 Medium")),
    (w!("Segoe UI"), w!("Segoe UI")),
];

unsafe fn create_face(height: i32, face: PCWSTR) -> HFONT {
    CreateFontW(
        height,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        0,
        face,
    )
}

unsafe fn face_resolves(font: HFONT, expected: &(PCWSTR, PCWSTR)) -> bool {
    let dc = GetDC(None);
    let old = SelectObject(dc, font.into());
    let mut buf = [0u16; 64];
    let len = GetTextFaceW(dc, Some(&mut buf)).max(0) as usize;
    let _ = SelectObject(dc, old);
    let _ = ReleaseDC(None, dc);
    let actual = String::from_utf16_lossy(&buf[..len]);
    [expected.0, expected.1].iter().any(|name| {
        let name = String::from_utf16_lossy(name.as_wide());
        let name = name.trim_end_matches('\0');
        actual == *name || actual.eq_ignore_ascii_case(name)
    })
}

unsafe fn face_font(size: i32, dpi: u32, candidates: &[(PCWSTR, PCWSTR)]) -> HFONT {
    let height = -paint::pixels(size, dpi);
    for expected in candidates {
        let font = create_face(height, expected.0);
        if face_resolves(font, expected) {
            return font;
        }
        let _ = DeleteObject(font.into());
    }
    create_face(height, w!("Segoe UI"))
}

pub unsafe fn fonts(hwnd: HWND, dpi: u32, ids: &[i32]) {
    let dark = BOOL(1);
    let _ = windows::Win32::Graphics::Dwm::DwmSetWindowAttribute(
        hwnd,
        windows::Win32::Graphics::Dwm::DWMWA_USE_IMMERSIVE_DARK_MODE,
        (&dark as *const BOOL).cast(),
        std::mem::size_of::<BOOL>() as u32,
    );
    let task_panel = GetDlgItem(Some(hwnd), 17).is_ok();
    let fonts = Box::new(Fonts {
        body: face_font(if task_panel { 14 } else { 16 }, dpi, BODY_FACES),
        title: face_font(if task_panel { 18 } else { 22 }, dpi, TITLE_FACES),
        caption: face_font(if task_panel { 12 } else { 14 }, dpi, BODY_FACES),
        result: face_font(22, dpi, TITLE_FACES),
    });
    for &id in ids {
        if let Ok(child) = GetDlgItem(Some(hwnd), id) {
            let font = match id {
                108 => fonts.title,
                102 if task_panel => fonts.title,
                103 if task_panel => fonts.result,
                102 | 110 => fonts.caption,
                105 => fonts.caption,
                _ => fonts.body,
            };
            SendMessageW(
                child,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );
            let mut class = [0u16; 16];
            let len = GetClassNameW(child, &mut class).max(0) as usize;
            if String::from_utf16_lossy(&class[..len]).eq_ignore_ascii_case("button") {
                let _ =
                    windows::Win32::UI::Shell::SetWindowSubclass(child, Some(button_proc), 1, 0);
            }
        }
    }
    release(hwnd);
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(fonts) as isize);
    super::frame::update(hwnd, dpi);
}

unsafe extern "system" fn button_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if msg == WM_MOUSEMOVE && GetWindowLongPtrW(hwnd, GWLP_USERDATA) == 0 {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1);
        let mut track = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            ..Default::default()
        };
        let _ = TrackMouseEvent(&mut track);
        let _ = InvalidateRect(Some(hwnd), None, false);
    } else if msg == WM_MOUSELEAVE {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    windows::Win32::UI::Shell::DefSubclassProc(hwnd, msg, wp, lp)
}

pub unsafe fn scroll(edit: HWND) {
    let dc = GetDC(Some(edit));
    let font = SendMessageW(edit, WM_GETFONT, None, None);
    let old = SelectObject(dc, HGDIOBJ(font.0 as *mut _));
    let mut metrics = TEXTMETRICW::default();
    let measured = GetTextMetricsW(dc, &mut metrics).as_bool();
    SelectObject(dc, old);
    ReleaseDC(Some(edit), dc);
    if measured {
        let mut rect = RECT::default();
        SendMessageW(
            edit,
            EM_GETRECT,
            None,
            Some(LPARAM((&mut rect as *mut RECT) as isize)),
        );
        let lines = SendMessageW(edit, EM_GETLINECOUNT, None, None).0 as i32;
        let _ = ShowScrollBar(
            edit,
            SB_VERT,
            lines * (metrics.tmHeight + metrics.tmExternalLeading) > rect.bottom - rect.top,
        );
        // Toggling a native scrollbar resets the edit's formatting rectangle.
        SendMessageW(
            edit,
            EM_SETRECT,
            None,
            Some(LPARAM((&rect as *const RECT) as isize)),
        );
    }
}
unsafe fn fill(dc: HDC, rect: &RECT, color: u32) {
    SetDCBrushColor(dc, rgb(color));
    FillRect(dc, rect, HBRUSH(GetStockObject(DC_BRUSH).0));
}
/// Called before each panel's behavioral window procedure.
pub unsafe fn message(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    match msg {
        WM_NCHITTEST => Some(super::frame::hit_test(hwnd, lp)),
        WM_ERASEBKGND => {
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            fill(HDC(wp.0 as *mut _), &rect, BACKGROUND);
            super::frame::border(hwnd, HDC(wp.0 as *mut _), &rect);
            Some(LRESULT(1))
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let dc = HDC(wp.0 as *mut _);
            let id = GetDlgCtrlID(HWND(lp.0 as *mut _));
            let task_panel = GetDlgItem(Some(hwnd), 17).is_ok();
            let background =
                if id == 100 && !task_panel || id == 10 && GetDlgItem(Some(hwnd), 1).is_ok() {
                    SURFACE
                } else {
                    BACKGROUND
                };
            SetTextColor(
                dc,
                rgb(match id {
                    101 | 109 => 0xEDB88F,
                    102 if task_panel => super::frame::status_color(hwnd),
                    103 if task_panel => TEXT,
                    100 | 106 | 107 if task_panel => MUTED,
                    102 | 105 | 110 => MUTED,
                    _ => TEXT,
                }),
            );
            SetBkColor(dc, rgb(background));
            SetDCBrushColor(dc, rgb(background));
            Some(LRESULT(GetStockObject(DC_BRUSH).0 as isize))
        }
        WM_DRAWITEM => {
            let item = &*(lp.0 as *const DRAWITEMSTRUCT);
            if item.CtlType != ODT_BUTTON {
                return None;
            }
            let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
            let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
            let primary = matches!(item.CtlID, 1 | 11);
            let danger = item.CtlID == 12;
            let window_button = matches!(item.CtlID, 15 | 16);
            let disclosure = matches!(item.CtlID, 14 | 17) && GetDlgItem(Some(hwnd), 17).is_ok();
            let hovered = GetWindowLongPtrW(item.hwndItem, GWLP_USERDATA) != 0;
            // 轻量化(2026-09-30):次级/危险按钮从实心色块改为幽灵描边——
            // 透明底 + 1px 边框 + 悬浮微填充;主按钮保留实心(唯一强引导),
            // 色彩收敛;窗口按钮保持纯图形。状态色三元组 = (底, 字, 框)。
            let (bg, fg, border) = if disabled {
                (BACKGROUND, 0xAAA39A, 0xD7CBB9)
            } else if window_button || disclosure {
                (BACKGROUND, TEXT, BACKGROUND)
            } else if primary {
                if pressed {
                    (0xB94D2B, 0xFFF9EF, 0xB94D2B)
                } else if hovered {
                    (0xE17A4D, 0xFFF9EF, 0xE17A4D)
                } else {
                    (0xD7653A, 0xFFF9EF, 0xD7653A)
                }
            } else if danger {
                if pressed {
                    (0xF0D6CF, 0x9D392B, 0xC56A58)
                } else if hovered {
                    (0xF5E2DC, 0x9D392B, 0xC56A58)
                } else {
                    (BACKGROUND, 0x9D392B, 0xC56A58)
                }
            } else if pressed {
                (0xE5D8C7, TEXT, 0xB8A994)
            } else if hovered {
                (0xF0E7D8, TEXT, 0xB8A994)
            } else {
                (BACKGROUND, TEXT, 0xC9BBA8)
            };
            let dc = item.hDC;
            let saved = SaveDC(dc);
            fill(dc, &item.rcItem, BACKGROUND);
            SetDCBrushColor(dc, rgb(bg));
            SelectObject(dc, GetStockObject(DC_BRUSH));
            SelectObject(dc, GetStockObject(NULL_PEN));
            let radius = paint::pixels(8, GetDpiForWindow(hwnd));
            let r = item.rcItem;
            let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, radius, radius);
            // 幽灵描边:非主/非窗口按钮描 1px 边框(主按钮框色=底色即不可见)。
            if border != bg {
                SelectObject(dc, GetStockObject(DC_PEN));
                SetDCPenColor(dc, rgb(border));
                SelectObject(dc, GetStockObject(NULL_BRUSH));
                let _ = RoundRect(dc, r.left, r.top, r.right - 1, r.bottom - 1, radius, radius);
            }
            let font = SendMessageW(item.hwndItem, WM_GETFONT, None, None);
            SelectObject(dc, HGDIOBJ(font.0 as *mut _));
            SetBkMode(dc, TRANSPARENT);
            SetTextColor(dc, rgb(fg));
            let mut label = vec![0u16; GetWindowTextLengthW(item.hwndItem).max(0) as usize + 1];
            let len = GetWindowTextW(item.hwndItem, &mut label).max(0) as usize;
            let mut text_rect = r;
            if window_button {
                SelectObject(dc, GetStockObject(DC_PEN));
                SetDCPenColor(dc, rgb(fg));
                let cx = (r.left + r.right) / 2;
                let cy = (r.top + r.bottom) / 2;
                let half = paint::pixels(5, GetDpiForWindow(hwnd));
                if item.CtlID == 15 {
                    let _ = MoveToEx(dc, cx - half, cy - half, None);
                    let _ = LineTo(dc, cx + half + 1, cy + half + 1);
                    let _ = MoveToEx(dc, cx - half, cy + half, None);
                    let _ = LineTo(dc, cx + half + 1, cy - half - 1);
                } else {
                    let _ = MoveToEx(dc, cx - half, cy, None);
                    let _ = LineTo(dc, cx + half + 1, cy);
                }
            } else {
                DrawTextW(
                    dc,
                    &mut label[..len],
                    &mut text_rect,
                    (if disclosure { DT_LEFT } else { DT_CENTER })
                        | DT_VCENTER
                        | DT_SINGLELINE
                        | DT_NOPREFIX,
                );
            }
            if item.itemState.0 & ODS_FOCUS.0 != 0 && item.itemState.0 & ODS_NOFOCUSRECT.0 == 0 {
                let inset = paint::pixels(4, GetDpiForWindow(hwnd));
                let _ = InflateRect(&mut text_rect, -inset, -inset);
                let _ = DrawFocusRect(dc, &text_rect);
            }
            let _ = RestoreDC(dc, saved);
            Some(LRESULT(1))
        }
        _ => None,
    }
}
