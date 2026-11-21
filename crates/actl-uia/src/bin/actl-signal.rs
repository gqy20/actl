//! Compact native display. Execution facts arrive exclusively through the side channel.
#![allow(unsafe_code, unsafe_op_in_unsafe_fn)]
#![windows_subsystem = "windows"]
#[path = "signal/action_flash.rs"]
mod action_flash;
#[path = "signal/controls.rs"]
mod controls;
#[path = "signal/flash_paint.rs"]
mod flash_paint;
#[path = "signal/flow_display.rs"]
mod flow_display;
#[path = "signal/flow_start.rs"]
mod flow_start;
#[path = "signal/flow_ui.rs"]
mod flow_ui;
#[path = "signal/foreground.rs"]
mod foreground;
#[path = "signal/frame.rs"]
mod frame;
#[path = "signal/handoff.rs"]
mod handoff;
#[path = "signal/handoff_audit.rs"]
mod handoff_audit;
#[path = "signal/icon.rs"]
mod icon;
#[path = "signal/input_diagnostics.rs"]
mod input_diagnostics;
#[path = "signal/input_sampler.rs"]
mod input_sampler;
#[path = "signal/input_watch.rs"]
mod input_watch;
#[path = "signal/model.rs"]
mod model;
#[path = "signal/overlay.rs"]
mod overlay;
#[path = "signal/paint.rs"]
mod paint;
#[path = "signal/panel.rs"]
mod panel;
#[cfg(test)]
#[path = "signal/panel_preview.rs"]
mod panel_preview;
#[path = "signal/panel_render.rs"]
mod panel_render;
#[path = "signal/pardon.rs"]
mod pardon;
#[path = "signal/perimeter.rs"]
mod perimeter;
#[path = "signal/popup.rs"]
mod popup;
#[path = "signal/probe.rs"]
mod probe;
#[path = "signal/probe_worker.rs"]
mod probe_worker;
#[path = "signal/record_ui.rs"]
mod record_ui;
#[path = "signal/shell.rs"]
mod shell;
#[path = "signal/task_notice.rs"]
mod task_notice;
#[path = "signal/ui_text.rs"]
mod ui_text;
#[path = "signal/web_details.rs"]
mod web_details;
fn main() {
    let result = unsafe {
        if std::env::args().any(|arg| arg == "--controls") {
            controls::run()
        } else {
            shell::run()
        }
    };
    if let Err(e) = result {
        eprintln!("INTERNAL: actl-signal: {e}");
        std::process::exit(1);
    }
}
