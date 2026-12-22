use crate::notepad::{local_actl, rejected, run_cancellable_local};
use crate::vision_decision;
use crate::window_actions::{Window, observe, schema, window_matches};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

pub(crate) const INSPECT: &str = "actl_inspect_window";
pub(crate) const INTERACT: &str = "actl_interact";
const MAX_STEPS: usize = 4;
const MAX_SCROLL_TICKS: u8 = 6;

pub(crate) fn schemas() -> [Value; 2] {
    let window = json!({"type":"object","properties":{"hwnd":{"type":"integer"},"pid":{"type":"integer"}},"required":["hwnd","pid"],"additionalProperties":false});
    let reference = json!({"type":"string","pattern":"^@e[0-9]+$"});
    let point = json!({"type":"array","items":{"type":"integer","minimum":0,"maximum":999},"minItems":2,"maxItems":2});
    let step = |kind, fields: Value, required: &[&str]| {
        let mut properties = fields;
        properties["kind"] = json!({"type":"string","enum":[kind]});
        let required = ["kind"]
            .into_iter()
            .chain(required.iter().copied())
            .collect::<Vec<_>>();
        json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
    };
    [
        schema(
            INSPECT,
            "Inspect one foreground window from actl_list_windows. Returns fresh scoped element refs and the window rectangle.",
            json!({"type":"object","properties":{"window":window,"geometry_only":{"type":"boolean"}},"required":["window"],"additionalProperties":false}),
        ),
        schema(
            INTERACT,
            "Run up to four requested actions against the last inspection. Use only for the user's request and refresh after a view change. Drag points are relative to the observed window: 0..999 for each axis. Drag requires screen sharing. Drawing and scrolling are delivered, not proof of application changes.",
            json!({"type":"object","properties":{
                "observation":{"type":"string"},
                "steps":{"type":"array","minItems":1,"maxItems":MAX_STEPS,"items":{"anyOf":[
                    step("click", json!({"target":reference}), &["target"]),
                    step("scroll", json!({"target":reference,"ticks":{"type":"integer","minimum":-6,"maximum":6}}), &["target","ticks"]),
                    step("scroll_until", json!({"target":reference,"label":{"type":"string","minLength":1,"maxLength":100},
                        "direction":{"type":"string","enum":["up","down"]},
                        "max_ticks":{"type":"integer","minimum":1,"maximum":MAX_SCROLL_TICKS}}),
                        &["target","label","direction","max_ticks"]),
                    step("press", json!({"target":reference,"key":{"type":"string","enum":["left","right","up","down","pageup","pagedown","home","end","tab"]}}), &["target","key"]),
                    step("drag", json!({"from":point,"to":point}), &["from","to"]),
                    step("move_monitor", json!({"monitor":{"type":"integer","minimum":0},
                        "position":{"type":"string","enum":["left","center","right"]}}), &["monitor"]),
                ]}}
            },"required":["observation","steps"],"additionalProperties":false}),
        ),
    ]
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Inspect {
    window: Window,
    #[serde(default)]
    geometry_only: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Batch {
    observation: String,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Click {
        target: String,
    },
    Scroll {
        target: String,
        ticks: i8,
    },
    ScrollUntil {
        target: String,
        label: String,
        direction: Direction,
        max_ticks: u8,
    },
    Press {
        target: String,
        key: Key,
    },
    Drag {
        from: [u16; 2],
        to: [u16; 2],
    },
    MoveMonitor {
        monitor: usize,
        position: Option<Position>,
    },
}

impl Step {
    fn kind(&self) -> &'static str {
        match self {
            Self::Click { .. } => "click",
            Self::Scroll { .. } => "scroll",
            Self::ScrollUntil { .. } => "scroll_until",
            Self::Press { .. } => "press",
            Self::Drag { .. } => "drag",
            Self::MoveMonitor { .. } => "move_monitor",
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Direction {
    Up,
    Down,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Position {
    Left,
    #[default]
    Center,
    Right,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Key {
    Left,
    Right,
    Up,
    Down,
    Pageup,
    Pagedown,
    Home,
    End,
    Tab,
}

impl Key {
    fn name(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Up => "up",
            Self::Down => "down",
            Self::Pageup => "pageup",
            Self::Pagedown => "pagedown",
            Self::Home => "home",
            Self::End => "end",
            Self::Tab => "tab",
        }
    }
}

pub(super) enum Request {
    Inspect(Inspect),
    Batch(Batch),
    Vision(vision_decision::Request),
}

pub(super) fn parse(tool: &str, args: &str) -> Option<Request> {
    if tool == vision_decision::TOOL {
        return vision_decision::parse(args).map(Request::Vision);
    }
    if tool == INSPECT {
        let inspect: Inspect = serde_json::from_str(args).ok()?;
        return inspect.window.valid().then_some(Request::Inspect(inspect));
    }
    let batch: Batch = serde_json::from_str(args).ok()?;
    (!batch.steps.is_empty()
        && batch.steps.len() <= MAX_STEPS
        && batch.steps.iter().all(|step| match step {
            Step::Scroll { ticks, .. } => (-6..=6).contains(ticks) && *ticks != 0,
            Step::ScrollUntil {
                label, max_ticks, ..
            } => {
                batch.steps.len() == 1
                    && (1..=MAX_SCROLL_TICKS).contains(max_ticks)
                    && (1..=100).contains(&label.trim().chars().count())
                    && !label.chars().any(char::is_control)
            }
            Step::Drag { from, to } => from != to && from.iter().chain(to).all(|n| *n < 1000),
            _ => true,
        }))
    .then_some(Request::Batch(batch))
}

pub(super) type Rect = [i32; 4];

pub(super) struct Observation {
    pub(super) id: String,
    pub(super) window: Window,
    pub(super) rect: Rect,
    pub(super) created: Instant,
    snapshot_id: Option<String>,
    pub(super) elements: Value,
    monitors: Value,
    pub(super) vision_used: bool,
}

pub(super) const OBSERVATION_TTL: Duration = Duration::from_secs(12);
pub(super) type State = Arc<Mutex<Option<Observation>>>;

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    request: Request,
    bin: &Path,
    session_id: &str,
    generation: &str,
    state: State,
    screen_enabled: bool,
    interrupted: impl Fn() -> bool,
) -> Value {
    match request {
        Request::Inspect(request) => {
            inspect(request, bin, &state, &interrupted).unwrap_or_else(rejected)
        }
        Request::Vision(request) => {
            vision_decision::consult(request, bin, &state, screen_enabled, &interrupted)
                .unwrap_or_else(rejected)
        }
        Request::Batch(request) => {
            let Some(obs) = state.lock().ok().and_then(|mut current| current.take()) else {
                return rejected("STALE_OBSERVATION");
            };
            if obs.id != request.observation || obs.created.elapsed() > OBSERVATION_TTL {
                return rejected("STALE_OBSERVATION");
            }
            let mut results = Vec::new();
            for step in request.steps {
                let started = Instant::now();
                let mut result = execute(
                    &step,
                    &obs,
                    bin,
                    session_id,
                    generation,
                    screen_enabled,
                    &interrupted,
                )
                .unwrap_or_else(rejected);
                result["kind"] = json!(step.kind());
                result["latency_ms"] = json!(started.elapsed().as_millis() as u64);
                let failed = result["ok"] != true;
                results.push(result);
                if failed {
                    break;
                }
            }
            let ok = results.iter().all(|result| result["ok"] == true);
            json!({"ok":ok,"verified":ok && results.iter().all(|result| result["verified"] == true),
                "code":results.last().and_then(|result| result["code"].as_str()),"steps":results})
        }
    }
}

fn inspect(
    request: Inspect,
    bin: &Path,
    state: &State,
    interrupted: &impl Fn() -> bool,
) -> Result<Value, &'static str> {
    state.lock().map_err(|_| "OBSERVATION_FAILED")?.take();
    let inventory = observe(bin, &["list-windows", "--native"], interrupted)?;
    let window = foreground(&inventory, &request.window)?;
    let rect = read_rect(&window["rect"])?;
    let (snapshot_id, elements) = if request.geometry_only {
        (None, json!([]))
    } else {
        let mut command = local_actl(bin);
        command.args([
            "snapshot",
            "--hwnd",
            &request.window.hwnd.to_string(),
            "--skeleton",
        ]);
        let (ok, output) = crate::notepad::run_local(command, interrupted)?;
        if !ok || output["ok"] != true {
            return Err(match output["error"]["code"].as_str() {
                Some("PROTOCOL") => "PROTOCOL",
                Some("ABORTED") => "ABORTED",
                _ => "OBSERVATION_FAILED",
            });
        }
        if output["data"]["window"]["pid"] != request.window.pid {
            return Err("TARGET_CHANGED");
        }
        let snapshot_id = output["snapshot_id"]
            .as_str()
            .ok_or("OBSERVATION_FAILED")?
            .to_owned();
        (Some(snapshot_id), output["data"]["elements"].clone())
    };
    let id = actl_core::new_snapshot_id();
    let result = json!({"ok":true,"verified":true,"observation":id,"window_rect":rect,"elements":elements,
        "monitors":inventory["monitors"]});
    let mut current = state.lock().map_err(|_| "OBSERVATION_FAILED")?;
    if interrupted() {
        return Err("ABORTED");
    }
    *current = Some(Observation {
        id,
        window: request.window,
        rect,
        created: Instant::now(),
        snapshot_id,
        elements,
        monitors: inventory["monitors"].clone(),
        vision_used: false,
    });
    Ok(result)
}

pub(super) fn foreground<'a>(
    inventory: &'a Value,
    window: &Window,
) -> Result<&'a Value, &'static str> {
    let windows = inventory["windows"]
        .as_array()
        .ok_or("OBSERVATION_FAILED")?;
    let current = windows
        .iter()
        .find(|item| item["foreground"] == true)
        .ok_or("TARGET_CHANGED")?;
    if current["owner_title"].is_string() || current["class"] == "#32770" {
        return Err("NEEDS_REVIEW");
    }
    window_matches(current, window)
        .then_some(current)
        .ok_or("TARGET_CHANGED")
}

pub(super) fn read_rect(value: &Value) -> Result<Rect, &'static str> {
    let rect: Rect = serde_json::from_value(value.clone()).map_err(|_| "OBSERVATION_FAILED")?;
    (rect[0] < rect[2] && rect[1] < rect[3])
        .then_some(rect)
        .ok_or("OBSERVATION_FAILED")
}

fn point(rect: Rect, relative: [u16; 2]) -> [i32; 2] {
    [
        rect[0] + (rect[2] - rect[0]) * i32::from(relative[0]) / 1000,
        rect[1] + (rect[3] - rect[1]) * i32::from(relative[1]) / 1000,
    ]
}

fn scroll_scope(obs: &Observation, target: &str, label: &str) -> Result<String, &'static str> {
    let element = obs
        .elements
        .as_array()
        .and_then(|elements| elements.iter().find(|e| e["ref"] == target))
        .ok_or("STALE_REF")?;
    let within = if let Some(id) = element["automation_id"]
        .as_str()
        .filter(|id| !id.is_empty())
    {
        json!({"id":id})
    } else if let (Some(role), Some(name)) = (
        element["role"].as_str(),
        element["name"].as_str().filter(|name| !name.is_empty()),
    ) {
        json!({"role":role,"name":name})
    } else {
        return Err("SCROLL_SCOPE_UNAVAILABLE");
    };
    Ok(format!(
        "uia:{}",
        json!({"match":{"name":label.trim()},"within":within})
    ))
}

fn label_visible(output: &Value) -> Result<bool, &'static str> {
    if output["ok"] == true {
        return output["data"]["properties"]["offscreen"]
            .as_bool()
            .map(|offscreen| !offscreen)
            .ok_or("OBSERVATION_FAILED");
    }
    match (
        output["error"]["code"].as_str(),
        output["error"]["evidence"]["phase"].as_str(),
    ) {
        (Some("NOT_FOUND"), Some("match")) => Ok(false),
        (Some("AMBIGUOUS"), _) => Err("SCROLL_TARGET_AMBIGUOUS"),
        (Some("NOT_FOUND"), Some("within")) => Err("STALE_OBSERVATION"),
        _ => Err("OBSERVATION_FAILED"),
    }
}

fn scroll_with_feedback(
    max_ticks: u8,
    interrupted: &impl Fn() -> bool,
    mut observe_label: impl FnMut() -> Result<bool, &'static str>,
    mut scroll_one: impl FnMut() -> Result<Value, &'static str>,
) -> Value {
    let started = Instant::now();
    let mut ticks = 0;
    let mut checks = Vec::new();
    let mut result = loop {
        if interrupted() {
            break rejected("ABORTED");
        }
        if started.elapsed() > OBSERVATION_TTL {
            break rejected("SCROLL_TIME_LIMIT");
        }
        let check_started = Instant::now();
        let visible = observe_label();
        checks.push(json!({"elapsed_ms":crate::audit::ms(check_started),
            "visible":visible.ok(),"code":visible.err()}));
        if interrupted() {
            break rejected("ABORTED");
        }
        match visible {
            Ok(true) => break json!({"ok":true,"verified":true,"status":"target_visible"}),
            Ok(false) if ticks == max_ticks => break rejected("SCROLL_TARGET_NOT_REACHED"),
            Ok(false) => {}
            Err(code) => break rejected(code),
        }
        if started.elapsed() > OBSERVATION_TTL {
            break rejected("SCROLL_TIME_LIMIT");
        }
        match scroll_one() {
            Ok(output) if output["ok"] == true => ticks += 1,
            Ok(output) => break output,
            Err(code) => break rejected(code),
        }
    };
    result["ticks_delivered"] = json!(ticks);
    result["visibility_checks"] = json!(checks);
    result
}

fn monitor_origin(dest: Rect, size: [i32; 2], position: Position) -> [i32; 2] {
    let gap = dest[2] - dest[0] - size[0];
    let offset = match position {
        Position::Left => 0,
        Position::Center => gap / 2,
        Position::Right => gap,
    };
    [
        dest[0] + offset,
        dest[1] + (dest[3] - dest[1] - size[1]) / 2,
    ]
}

pub(super) fn click_needs_review(label: &str) -> bool {
    let label = label.to_lowercase();
    [
        "send", "submit", "delete", "remove", "buy", "pay", "purchase", "save", "publish",
        "install", "发送", "提交", "删除", "移除", "购买", "支付", "保存", "发布", "安装", "确认",
        "确定", "授权", "允许",
    ]
    .iter()
    .any(|word| label.contains(word))
}

fn execute(
    step: &Step,
    obs: &Observation,
    bin: &Path,
    session_id: &str,
    generation: &str,
    screen_enabled: bool,
    interrupted: &impl Fn() -> bool,
) -> Result<Value, &'static str> {
    if interrupted() {
        return Err("ABORTED");
    }
    let inventory = observe(bin, &["list-windows", "--native"], interrupted)?;
    let window = foreground(&inventory, &obs.window)?;
    let rect = read_rect(&window["rect"])?;
    if rect != obs.rect {
        return Err("STALE_OBSERVATION");
    }
    let hwnd = obs.window.hwnd.to_string();
    let app = format!("hwnd:{hwnd}");
    if let Step::ScrollUntil {
        target,
        label,
        direction,
        max_ticks,
    } = step
    {
        let selector = scroll_scope(obs, target, label)?;
        let tick = Step::Scroll {
            target: target.clone(),
            ticks: match direction {
                Direction::Up => -1,
                Direction::Down => 1,
            },
        };
        return Ok(scroll_with_feedback(
            *max_ticks,
            interrupted,
            || {
                let mut reader = local_actl(bin);
                reader.args(["get", &selector, "--property", "offscreen", "--app", &app]);
                let (_, output) = crate::notepad::run_local(reader, interrupted)?;
                let inventory = observe(bin, &["list-windows", "--native"], interrupted)?;
                if read_rect(&foreground(&inventory, &obs.window)?["rect"])? != obs.rect {
                    return Err("STALE_OBSERVATION");
                }
                label_visible(&output)
            },
            || {
                execute(
                    &tick,
                    obs,
                    bin,
                    session_id,
                    generation,
                    screen_enabled,
                    interrupted,
                )
            },
        ));
    }
    let mut command = local_actl(bin);
    command
        .env(
            "ACTL_TASK_ID",
            actl_core::realtime::window_action_task(session_id),
        )
        .env("ACTL_EXECUTION_GENERATION", generation)
        .env("ACTL_REALTIME_FOREGROUND_HWND", &hwnd)
        .env("ACTL_REALTIME_FOREGROUND_PID", obs.window.pid.to_string());

    let mut expected_monitor = None;
    match step {
        Step::Click { target } | Step::Scroll { target, .. } | Step::Press { target, .. } => {
            let snapshot = obs.snapshot_id.as_deref().ok_or("STALE_OBSERVATION")?;
            let element = obs
                .elements
                .as_array()
                .and_then(|elements| elements.iter().find(|e| e["ref"] == *target))
                .ok_or("STALE_REF")?;
            match step {
                Step::Click { .. } => {
                    let label = element["name"]
                        .as_str()
                        .filter(|name| !name.trim().is_empty())
                        .ok_or("NEEDS_REVIEW")?;
                    if click_needs_review(label) {
                        return Err("NEEDS_REVIEW");
                    }
                    command.args(["click", target]);
                }
                Step::Scroll { ticks, .. } => {
                    command.args([
                        "scroll",
                        target,
                        if *ticks < 0 { "--up" } else { "--down" },
                        &ticks.unsigned_abs().to_string(),
                    ]);
                }
                Step::Press { key, .. } => {
                    command.args(["press", key.name(), "--target", target]);
                }
                _ => return Err("PROTOCOL"),
            }
            command.args(["--app", &app, "--snapshot", snapshot]);
        }
        Step::Drag { from, to } => {
            if !screen_enabled {
                return Err("SCREEN_REQUIRED");
            }
            let [x1, y1] = point(rect, *from);
            let [x2, y2] = point(rect, *to);
            command.args([
                "drag",
                &format!("xy:{x1},{y1}"),
                &format!("xy:{x2},{y2}"),
                "--app",
                &app,
                "--human",
            ]);
        }
        Step::MoveMonitor { monitor, position } => {
            if inventory["monitors"] != obs.monitors {
                return Err("STALE_OBSERVATION");
            }
            let dest = read_rect(&inventory["monitors"][*monitor]["rect"])?;
            let [width, height] = [rect[2] - rect[0], rect[3] - rect[1]];
            if width > dest[2] - dest[0] || height > dest[3] - dest[1] {
                return Err("WINDOW_DOES_NOT_FIT");
            }
            let [x, y] = monitor_origin(dest, [width, height], position.unwrap_or_default());
            command.args([
                "resize-window",
                "--hwnd",
                &hwnd,
                "--width",
                &width.to_string(),
                "--height",
                &height.to_string(),
                &format!("--x={x}"),
                &format!("--y={y}"),
            ]);
            expected_monitor = Some((dest, [x, y, x + width, y + height], *position));
        }
        Step::ScrollUntil { .. } => return Err("PROTOCOL"),
    }
    let (status, output) = run_cancellable_local(command, interrupted)?;
    if !status || output["ok"] != true {
        let mut failure = rejected(if interrupted() {
            "RESULT_UNCERTAIN"
        } else {
            "ACTION_FAILED"
        });
        if let Ok(code) =
            serde_json::from_value::<actl_core::ErrorCode>(output["error"]["code"].clone())
        {
            failure["actl_code"] = json!(code);
        }
        return Ok(failure);
    }
    if let Some((dest, expected, position)) = expected_monitor {
        let verification_started = std::time::Instant::now();
        let actual = observe(
            bin,
            &["list-windows", "--native", "--hwnd", &hwnd],
            interrupted,
        )
        .ok()
        .and_then(|inventory| {
            let window = &inventory["windows"][0];
            (window["pid"] == obs.window.pid)
                .then(|| read_rect(&window["rect"]).ok())
                .flatten()
        });
        let verified = actual.is_some_and(|moved| {
            let contained = moved[0] >= dest[0]
                && moved[1] >= dest[1]
                && moved[2] <= dest[2]
                && moved[3] <= dest[3];
            contained
                && (position.is_none()
                    || (moved[0].abs_diff(expected[0]) <= 8 && moved[2].abs_diff(expected[2]) <= 8))
        });
        let mut result = if verified {
            json!({"ok":true,"verified":true,"status":"moved"})
        } else {
            rejected("RESULT_UNCERTAIN")
        };
        result["actual_rect"] = json!(actual);
        result["verification_ms"] = json!(crate::audit::ms(verification_started));
        return Ok(result);
    }
    Ok(json!({"ok":true,"verified":false,"status":"delivered"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_stops_before_a_tick_when_visible_and_as_soon_as_target_appears() {
        let deliver = || Ok(json!({"ok":true}));
        let result =
            scroll_with_feedback(6, &|| false, || Ok(true), || panic!("unexpected scroll"));
        assert_eq!(result["verified"], true);
        assert_eq!(result["ticks_delivered"], 0);

        let mut checks = [Ok(false), Ok(false), Ok(true)].into_iter();
        let result = scroll_with_feedback(6, &|| false, || checks.next().unwrap(), deliver);
        assert_eq!(result["verified"], true);
        assert_eq!(result["ticks_delivered"], 2);
        assert_eq!(result["visibility_checks"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn scroll_stops_on_cancel_unknown_or_budget_without_replaying_actions() {
        use std::cell::Cell;
        let stopped = Cell::new(false);
        let result = scroll_with_feedback(
            6,
            &|| stopped.get(),
            || {
                stopped.set(true);
                Ok(false)
            },
            || panic!("cancelled during observation"),
        );
        assert_eq!(result["code"], "ABORTED");
        assert_eq!(result["ticks_delivered"], 0);

        stopped.set(false);
        let result = scroll_with_feedback(
            6,
            &|| stopped.get(),
            || Ok(false),
            || {
                stopped.set(true);
                Ok(json!({"ok":true}))
            },
        );
        assert_eq!(result["code"], "ABORTED");
        assert_eq!(result["ticks_delivered"], 1);
        assert_eq!(result["visibility_checks"].as_array().unwrap().len(), 1);

        let unknown = scroll_with_feedback(
            6,
            &|| false,
            || Err("OBSERVATION_FAILED"),
            || panic!("unknown is not absence"),
        );
        assert_eq!(unknown["code"], "OBSERVATION_FAILED");
        let exhausted = scroll_with_feedback(2, &|| false, || Ok(false), || Ok(json!({"ok":true})));
        assert_eq!(exhausted["code"], "SCROLL_TARGET_NOT_REACHED");
        assert_eq!(exhausted["ticks_delivered"], 2);
    }

    #[test]
    fn scroll_distinguishes_hidden_target_from_missing_container_and_rejects_batching() {
        let error =
            |phase| json!({"ok":false,"error":{"code":"NOT_FOUND","evidence":{"phase":phase}}});
        assert_eq!(label_visible(&error("match")), Ok(false));
        assert_eq!(label_visible(&error("within")), Err("STALE_OBSERVATION"));
        assert_eq!(
            label_visible(&json!({"ok":true,"data":{"properties":{"offscreen":true}}})),
            Ok(false)
        );
        assert_eq!(
            label_visible(&json!({"ok":true,"data":{"properties":{}}})),
            Err("OBSERVATION_FAILED")
        );
        assert!(
            parse(
                INTERACT,
                r#"{"observation":"s1","steps":[{"kind":"scroll_until",
            "target":"@e1","label":"Apps","direction":"down","max_ticks":2}]}"#
            )
            .is_some()
        );
        assert!(parse(INTERACT, r#"{"observation":"s1","steps":[{"kind":"scroll_until",
            "target":"@e1","label":"Apps","direction":"down","max_ticks":2},{"kind":"click","target":"@e2"}]}"#).is_none());
    }

    #[test]
    fn monitor_placement_uses_monitor_coordinates() {
        let rect = [-1920, -200, 0, 880];
        assert_eq!(
            monitor_origin(rect, [800, 600], Position::Left),
            [-1920, 40]
        );
        assert_eq!(
            monitor_origin(rect, [800, 600], Position::Center),
            [-1360, 40]
        );
        assert_eq!(
            monitor_origin(rect, [800, 600], Position::Right),
            [-800, 40]
        );
    }

    #[test]
    fn constrains_targets_and_maps_points_on_a_negative_origin_monitor() {
        assert_eq!(point([-1000, 100, 0, 900], [500, 250]), [-500, 300]);
        assert!(
            parse(
                INTERACT,
                r#"{"observation":"s1","steps":[{"kind":"press","target":"@e1","key":"ctrl+s"}]}"#
            )
            .is_none()
        );
        assert!(
            parse(
                INTERACT,
                r#"{"observation":"s1","steps":[{"kind":"drag","from":[4,4],"to":[1000,0]}]}"#
            )
            .is_none()
        );
        assert!(
            parse(
                INTERACT,
                r#"{"observation":"s1","steps":[{"kind":"scroll","target":"@e1","ticks":-2}]}"#
            )
            .is_some()
        );
        assert!(click_needs_review("Save As"));
        assert!(!click_needs_review("Next page"));
    }
}
