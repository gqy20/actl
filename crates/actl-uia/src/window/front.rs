use super::{CaptureMode, WindowEntry, capture_window, classify_front_text, parse_hwnd};
use actl_core::{CtlError, UiNode};
use serde_json::{Value, json};

fn owned_surface(window: &WindowEntry) -> Value {
    let mut entry = json!({"hwnd": window.hwnd, "title": window.title, "class": window.class,
        "visible": window.visible, "foreground": window.foreground});
    if let Some(hwnd) = window.hwnd {
        let (texts, buttons) = crate::native_windows::owned_child_texts(
            windows::Win32::Foundation::HWND(hwnd as *mut _),
        );
        if !texts.is_empty() {
            entry["texts"] = json!(texts);
        }
        if !buttons.is_empty() {
            entry["buttons"] = json!(buttons);
        }
    }
    entry
}

pub fn front_report(app: &str) -> Result<Value, CtlError> {
    // Background providers can stall. The native owned-window check still applies.
    let windows = crate::native_windows::native_windows()?;
    let bound = app.strip_prefix("hwnd:").map(parse_hwnd).transpose()?;
    let anchors: Vec<_> = windows
        .iter()
        .filter(|w| {
            w.visible && bound.map_or_else(|| w.title.contains(app), |hwnd| w.hwnd == Some(hwnd))
        })
        .collect();
    let owned_by = |title: &str| {
        windows
            .iter()
            .filter(|w| w.visible && w.owner_title.as_deref() == Some(title))
            .map(owned_surface)
            .collect::<Vec<_>>()
    };
    if let Some(anchor) = anchors.first()
        && !anchors.iter().any(|w| w.foreground)
    {
        let owned = owned_by(&anchor.title);
        return Ok(json!({
            "anchor_foreground": false,
            "in_tree_skipped": "anchor_not_foreground",
            "front_clear": owned.is_empty(),
            "window": {"title": anchor.title},
            "in_tree": [],
            "owned": owned,
        }));
    }
    let (capture, frame_chrome) = capture_window(Some(app), CaptureMode::Front(bound))?;
    capture.require_complete()?;
    let window = capture.window;
    let main = windows
        .iter()
        .find(|w| bound.map_or_else(|| w.title == window.title, |hwnd| w.hwnd == Some(hwnd)));
    let owned = owned_by(&window.title);
    let surfaces = front_surfaces(&capture.nodes, &frame_chrome);
    Ok(json!({
        "anchor_foreground": true,
        "window": {"title": window.title, "class": window.class, "pid": window.pid,
                   "hwnd": main.and_then(|w| w.hwnd), "foreground": main.map(|w| w.foreground)},
        "front_clear": owned.is_empty() && surfaces.is_empty(),
        "owned": owned,
        "in_tree": surfaces,
    }))
}

fn front_surfaces(nodes: &[UiNode], frame_chrome: &[usize]) -> Vec<Value> {
    let mut surfaces = Vec::new();
    let mut index = 0;
    while index < nodes.len() {
        let node = &nodes[index];
        index += 1;
        if node.role != "Window" || node.depth == 0 || frame_chrome.contains(&(index - 1)) {
            continue;
        }
        let mut texts = Vec::new();
        let mut buttons = Vec::new();
        if let Some(name) = node.name.as_deref().filter(|s| !s.is_empty()) {
            texts.push(name);
        }
        while index < nodes.len() && nodes[index].depth > node.depth {
            let inner = &nodes[index];
            if let Some(name) = inner.name.as_deref().filter(|s| !s.is_empty()) {
                match inner.role.as_str() {
                    "Button" => buttons.push(name),
                    "Text" => texts.push(name),
                    _ => {}
                }
            }
            index += 1;
        }
        if !texts.is_empty() || !buttons.is_empty() {
            let text = texts.join(" ");
            surfaces.push(json!({
                "name": node.name.as_deref().unwrap_or_default(),
                "text": text,
                "buttons": buttons,
                "classification": classify_front_text(&text),
            }));
        }
    }
    surfaces
}

#[cfg(test)]
mod tests {
    #[test]
    fn ignores_frame_chrome_but_still_reports_dialogs_inside_it() {
        let node = |depth, role: &str, name: &str| actl_core::UiNode {
            depth,
            role: role.into(),
            name: Some(name.into()),
            automation_id: None,
            parent: None,
        };
        let tree = [
            node(0, "Window", "设置"),
            node(1, "Window", "设置"),
            node(2, "Button", "关闭"),
            node(1, "Window", "设置"),
            node(2, "Button", "Windows 更新"),
            node(2, "Window", "确认"),
            node(3, "Button", "确定"),
        ];
        let surfaces = super::front_surfaces(&tree, &[1, 3]);
        assert_eq!(surfaces.len(), 1);
        assert_eq!(surfaces[0]["name"], "确认");
        assert_eq!(surfaces[0]["buttons"], serde_json::json!(["确定"]));
        assert!(!super::front_surfaces(&tree, &[]).is_empty());
    }
}
