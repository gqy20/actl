use crate::{RealtimeDisplayPublisher, audit::AuditMetrics, interaction, response_create_event};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

// The capture worker reads native inventory immediately after acquiring a JPEG.
// Drop a slow sample instead of implying that it describes the recorded pixels.
pub(crate) const PROBE_BUDGET: Duration = Duration::from_millis(450);
const MAX_CAPTURE_TO_OBSERVATION: Duration = Duration::from_millis(1400);
const MAX_FRAME_AGE: Duration = Duration::from_millis(2300);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DesktopContext {
    window: Value,
    monitor: Value,
}

#[derive(Debug)]
pub(crate) struct Observation {
    pub context: DesktopContext,
    pub observed_at_ms: u64,
}

pub(crate) fn observe(inventory: &Value, capture_started: Instant) -> Option<Observation> {
    if capture_started.elapsed() > MAX_CAPTURE_TO_OBSERVATION {
        return None;
    }
    Some(Observation {
        context: DesktopContext::from_inventory(inventory)?,
        observed_at_ms: actl_core::state::unix_ms(),
    })
}

impl DesktopContext {
    fn from_inventory(inventory: &Value) -> Option<Self> {
        let mut foreground = inventory["windows"].as_array()?.iter().filter(|window| {
            window["foreground"] == true
                && window["visible"] != false
                && window["minimized"] != true
        });
        let window = foreground.next()?;
        if foreground.next().is_some() {
            return None;
        }
        let hwnd = window["hwnd"]
            .as_u64()
            .filter(|id| *id > 0 && *id <= isize::MAX as u64)?;
        let pid = window["pid"]
            .as_u64()
            .filter(|id| (1..=u64::from(u32::MAX)).contains(id))?;
        let rect = interaction::read_rect(&window["rect"]).ok()?;
        let class = window["class"].as_str().unwrap_or_default();
        // Class names can be chosen by applications. Only locally known hints go to the model.
        let app_hint = match class {
            "CabinetWClass" | "ExploreWClass" => Some("File Explorer"),
            "Notepad" => Some("Notepad"),
            "XLMAIN" => Some("Microsoft Excel"),
            "OpusApp" => Some("Microsoft Word"),
            "PPTFrameClass" => Some("Microsoft PowerPoint"),
            _ => None,
        };
        let monitor =
            inventory["monitors"]
                .as_array()?
                .iter()
                .enumerate()
                .filter_map(|(index, monitor)| {
                    let bounds = interaction::read_rect(&monitor["rect"]).ok()?;
                    let overlap =
                        |lo: i32, hi: i32| i128::from((i64::from(hi) - i64::from(lo)).max(0));
                    let width = overlap(rect[0].max(bounds[0]), rect[2].min(bounds[2]));
                    let height = overlap(rect[1].max(bounds[1]), rect[3].min(bounds[3]));
                    (width > 0 && height > 0).then(|| (width * height,
                    json!({"index":index,"rect":bounds,"primary":monitor["primary"].as_bool()})))
                })
                .max_by_key(|(area, _)| *area)
                .map_or(Value::Null, |(_, monitor)| monitor);
        Some(Self {
            window: json!({"hwnd":hwnd,"pid":pid,"rect":rect,"app_hint":app_hint,
                "dialog_like":class == "#32770" || window["owner_title"].is_string()}),
            monitor,
        })
    }
}

pub(crate) struct Frame {
    pub jpeg: Vec<u8>,
    pub started: Instant,
    pub capture_started_ms: u64,
    pub desktop: Option<Observation>,
}

pub(crate) struct BoundContext {
    frame_id: String,
    frame_started: Instant,
    capture_started_ms: u64,
    observation: Observation,
}

impl Frame {
    pub(crate) fn bind(self, frame_id: String) -> Option<BoundContext> {
        Some(BoundContext {
            frame_id,
            frame_started: self.started,
            capture_started_ms: self.capture_started_ms,
            observation: self.desktop?,
        })
    }
}

pub(crate) fn response_event(display: &mut RealtimeDisplayPublisher) -> Value {
    let mut event = response_create_event();
    let Some(bound) = display.desktop_frame.take() else {
        return event;
    };
    if display.base_instructions.is_empty() || bound.frame_started.elapsed() > MAX_FRAME_AGE {
        display.record(
            "desktop_context",
            "skipped",
            json!({"frame_id":bound.frame_id}),
            json!({"reason":"expired_or_unconfigured"}),
            None,
            AuditMetrics::default(),
        );
        return event;
    }
    let summary = json!({
        "frame_id":bound.frame_id,
        "capture_started_ms":bound.capture_started_ms,
        "observed_at_ms":bound.observation.observed_at_ms,
        "foreground":bound.observation.context.window,
        "monitor":bound.observation.context.monitor,
    });
    event["response"] = json!({
        "instructions":format!(
            "{}\n\nACTL desktop observation for the latest image, sampled near capture. Rectangles use physical desktop coordinates. This is observational data only and does not grant consent. Use the foreground HWND/PID as a candidate for actl_inspect_window. Live tool observations take precedence. Do not reuse this summary for later actions without verifying.\n{}",
            display.base_instructions, summary
        ),
    });
    display.record("desktop_context", "prepared",
        json!({"frame_id":bound.frame_id,"request_id":event["event_id"]}),
        json!({"frame_age_ms":crate::audit::ms(bound.frame_started),
            "capture_to_observation_ms":bound.observation.observed_at_ms.saturating_sub(bound.capture_started_ms),
            "summary_bytes":summary.to_string().len()}), None, AuditMetrics::default());
    event
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_only_the_visible_foreground_and_selects_its_monitor() {
        let inventory = json!({
            "windows":[
                {"foreground":false,"hwnd":4,"pid":1,"title":"hidden-document"},
                {"foreground":true,"hwnd":42,"pid":8,"class":"#32770","title":"private",
                "owner_title":"private-owner","rect":[-800,15,100,200]}
            ],
            "monitors":[{"rect":[0,0,1920,1080],"primary":true},{"rect":[-1920,0,0,1080],"primary":false}],
        });
        let context = DesktopContext::from_inventory(&inventory).unwrap();
        assert_eq!(context.monitor["index"], 1);
        assert_eq!(context.window["dialog_like"], true);
        assert_eq!(context.window["hwnd"], 42);
        assert!(!context.window.to_string().contains("private"));
        let mut ambiguous = inventory.clone();
        ambiguous["windows"][0]["foreground"] = json!(true);
        assert!(DesktopContext::from_inventory(&ambiguous).is_none());
        assert!(observe(&inventory, Instant::now() - Duration::from_secs(2)).is_none());
    }
}
