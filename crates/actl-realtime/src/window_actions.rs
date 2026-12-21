//! Model-facing application lifecycle tools. Execution still goes through ACTL and its companion.
use super::*;
use crate::interaction;
use crate::notepad::{PendingWrite, local_actl, rejected, run_local};
use actl_core::{realtime::window_action_task, state::SignalPaths};
use std::{
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

pub const OPEN: &str = "actl_open_app";
pub const FOCUS: &str = "actl_switch_window";
pub const CLOSE: &str = "actl_close_window";

pub(crate) fn action(name: &str) -> Option<&'static str> {
    match name {
        OPEN => Some(OPEN),
        FOCUS => Some(FOCUS),
        CLOSE => Some(CLOSE),
        interaction::INSPECT => Some(interaction::INSPECT),
        interaction::INTERACT => Some(interaction::INTERACT),
        _ => None,
    }
}

pub(crate) fn schemas() -> [Value; 3] {
    [
        schema(
            OPEN,
            "Open an app by name on the user's request. For Windows Settings, use Settings, Display Settings, Sound Settings, or Bluetooth Settings directly. Never pass a path, URL, command, or arguments.",
            json!({"type":"object","properties":{"app":{"type":"string","maxLength":60}},"required":["app"],"additionalProperties":false}),
        ),
        schema(
            FOCUS,
            "Switch to a window from the latest actl_list_windows result. Use its exact hwnd and pid.",
            window_parameters(),
        ),
        schema(
            CLOSE,
            "Gracefully close one window from the latest actl_list_windows result. If the app asks to save or the outcome is uncertain, tell the user and do not retry.",
            window_parameters(),
        ),
    ]
}

pub(super) fn schema(name: &str, description: &str, parameters: Value) -> Value {
    json!({"type":"function","function":{"name":name,"description":description,"parameters":parameters}})
}

fn window_parameters() -> Value {
    json!({"type":"object","properties":{"hwnd":{"type":"integer","minimum":1},"pid":{"type":"integer","minimum":1}},
        "required":["hwnd","pid"],"additionalProperties":false})
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct App {
    app: String,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Window {
    pub hwnd: u64,
    pub pid: u32,
}

impl Window {
    pub(super) fn valid(self) -> bool {
        self.hwnd > 0 && self.hwnd <= isize::MAX as u64 && self.pid > 0
    }
}

enum Target {
    App(String),
    Settings(&'static str),
    Window(Window),
    Interaction(interaction::Request),
}

fn target(tool: &str, arguments: &str) -> Option<Target> {
    if matches!(tool, interaction::INSPECT | interaction::INTERACT) {
        return interaction::parse(tool, arguments).map(Target::Interaction);
    }
    if tool == OPEN {
        let app = serde_json::from_str::<App>(arguments).ok()?.app;
        let name = app.trim();
        return (!name.is_empty()
            && name.len() <= 96
            && name.chars().count() <= 60
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '(' | ')')))
        .then(|| match settings_uri(name) {
            Some(uri) => Target::Settings(uri),
            None => Target::App(name.to_owned()),
        });
    }
    let window: Window = serde_json::from_str(arguments).ok()?;
    window.valid().then_some(Target::Window(window))
}

pub struct WindowSession {
    bin: PathBuf,
    id: String,
    generation: String,
    observation: interaction::State,
}

impl WindowSession {
    pub fn from_companion() -> Option<Self> {
        let id = env::var(actl_core::realtime::WINDOW_SESSION_ENV).ok()?;
        if id.is_empty()
            || id.len() > 64
            || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
        let paths = SignalPaths::default();
        let generation = paths.execution_generation().ok()?;
        let bin = env::current_exe().ok()?.with_file_name("actl.exe");
        (!paths.stop_requested() && bin.is_file()).then_some(Self {
            bin,
            id,
            generation,
            observation: Default::default(),
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn invalidate_observation(&self) {
        if let Ok(mut observation) = self.observation.lock() {
            observation.take();
        }
    }

    pub(crate) fn start(
        &self,
        tool: &'static str,
        event: &Value,
        call_id: &str,
        screen_enabled: bool,
    ) -> Result<PendingWrite, Value> {
        let Some(target) = event["arguments"]
            .as_str()
            .and_then(|args| target(tool, args))
        else {
            return Err(function_call_output(call_id, rejected("PROTOCOL")));
        };
        let command = local_actl(&self.bin);
        let bin = self.bin.clone();
        let id = self.id.clone();
        let generation = self.generation.clone();
        let observation = self.observation.clone();
        Ok(PendingWrite::spawn(
            call_id,
            tool,
            Some(&self.id),
            move |cancelled| {
                let paths = SignalPaths::default();
                let interrupted = || {
                    cancelled.load(Ordering::Acquire)
                        || paths.stop_requested()
                        || paths.read_realtime_control(&id).is_some_and(|control| {
                            matches!(control.command.as_str(), "pause" | "takeover" | "stop")
                        })
                };
                let mut command = command;
                command
                    .env("ACTL_TASK_ID", window_action_task(&id))
                    .env("ACTL_EXECUTION_GENERATION", &generation);
                if let Target::Interaction(request) = target {
                    interaction::run(
                        request,
                        &bin,
                        &id,
                        &generation,
                        observation,
                        screen_enabled,
                        interrupted,
                    )
                } else {
                    run(tool, target, &bin, command, interrupted)
                }
            },
        ))
    }
}

pub(super) fn observe(
    bin: &Path,
    args: &[&str],
    interrupted: &impl Fn() -> bool,
) -> Result<Value, &'static str> {
    let mut command = local_actl(bin);
    command.args(args);
    let (success, output) = run_local(command, interrupted)?;
    if success && output["ok"] == true {
        Ok(output["data"].clone())
    } else if output["error"]["code"] == "NOT_FOUND" {
        Err("NOT_FOUND")
    } else {
        Err("OBSERVATION_FAILED")
    }
}

fn run(
    tool: &str,
    target: Target,
    bin: &Path,
    mut command: Command,
    interrupted: impl Fn() -> bool,
) -> Value {
    let result = (|| {
        let windows = observe(bin, &["list-windows", "--native"], &interrupted)?;
        let windows = windows["windows"].as_array().ok_or("OBSERVATION_FAILED")?;
        if windows.iter().any(|window| {
            window["foreground"] == true
                && (window["owner_title"].is_string() || window["class"] == "#32770")
        }) {
            return Err("NEEDS_REVIEW");
        }
        match target {
            Target::Interaction(_) => return Err("PROTOCOL"),
            Target::Settings(uri) => {
                let explorer = PathBuf::from(env::var_os("SystemRoot").ok_or("NOT_FOUND")?)
                    .join("explorer.exe");
                command.arg("launch").arg("--").arg(explorer).arg(uri);
            }
            Target::App(name) => {
                let path = match system_app(&name) {
                    Some(path) => path,
                    None => installed_app(&observe(bin, &["app-locate", &name], &interrupted)?)?,
                };
                command.arg("launch").arg("--").arg(path);
            }
            Target::Window(target) => {
                let window = windows
                    .iter()
                    .find(|w| window_matches(w, &target))
                    .ok_or("TARGET_CHANGED")?;
                if tool == FOCUS && window["foreground"] == true {
                    return Ok(json!({"ok":true,"verified":true,"status":"foreground"}));
                }
                command.args([
                    if tool == FOCUS {
                        "focus-window"
                    } else {
                        "close-window"
                    },
                    "--hwnd",
                    &target.hwnd.to_string(),
                ]);
            }
        }
        let (success, value) = run_local(command, &interrupted)?;
        Ok(outcome(tool, success, &value))
    })();
    result.unwrap_or_else(rejected)
}

pub(super) fn window_matches(window: &Value, target: &Window) -> bool {
    window["hwnd"] == target.hwnd
        && window["pid"] == target.pid
        && !window["owner_title"].is_string()
        && window["class"] != "#32770"
        && window["title"]
            .as_str()
            .is_some_and(|title| !title.trim().is_empty())
        && (window["visible"] != false || window["minimized"] == true)
}

fn settings_uri(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "设置" | "windows 设置" | "系统设置" | "settings" | "windows settings" => {
            Some("ms-settings:")
        }
        "显示设置" | "屏幕设置" | "display settings" => Some("ms-settings:display"),
        "声音设置" | "音频设置" | "sound settings" => Some("ms-settings:sound"),
        "蓝牙设置" | "bluetooth settings" => Some("ms-settings:bluetooth"),
        _ => None,
    }
}

fn system_app(name: &str) -> Option<PathBuf> {
    let exe = match name.to_ascii_lowercase().as_str() {
        "记事本" | "notepad" => "notepad.exe",
        "计算器" | "calculator" | "calc" => "calc.exe",
        _ => return None,
    };
    let path = PathBuf::from(env::var_os("SystemRoot")?)
        .join("System32")
        .join(exe);
    path.is_file().then_some(path)
}

fn installed_app(data: &Value) -> Result<PathBuf, &'static str> {
    let items = data["candidates"].as_array().ok_or("OBSERVATION_FAILED")?;
    if let Some(path) = items
        .iter()
        .find(|item| item["channel"] == "app-registry")
        .and_then(|item| item["path"].as_str())
        .map(PathBuf::from)
    {
        return permitted_executable(&path)
            .then_some(path)
            .ok_or("APP_NOT_PERMITTED");
    }
    let mut candidates = items
        .iter()
        .filter(|item| {
            matches!(
                item["channel"].as_str(),
                Some("app-registry" | "app-paths" | "start-menu")
            )
        })
        .filter_map(|item| item["path"].as_str().map(PathBuf::from))
        .filter(|path| permitted_executable(path));
    let path = candidates.next().ok_or("APP_NOT_REGISTERED")?;
    if candidates.next().is_some() {
        return Err("AMBIGUOUS");
    }
    Ok(path)
}

fn permitted_executable(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        && path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| {
                !matches!(
                    stem.to_ascii_lowercase().as_str(),
                    "cmd"
                        | "powershell"
                        | "pwsh"
                        | "wscript"
                        | "cscript"
                        | "mshta"
                        | "rundll32"
                        | "msiexec"
                        | "regsvr32"
                        | "wsl"
                        | "python"
                        | "pythonw"
                        | "node"
                        | "bash"
                        | "conhost"
                        | "windowsterminal"
                        | "wt"
                        | "actl"
                        | "actl-signal"
                        | "actl-realtime"
                )
            })
}

fn outcome(tool: &str, success: bool, output: &Value) -> Value {
    if success && output["ok"] == true {
        return match tool {
            OPEN => json!({"ok":true,"verified":false,"status":"launch_requested"}),
            FOCUS => json!({"ok":true,"verified":true,"status":"foreground"}),
            _ => json!({"ok":true,"verified":true,"status":"closed"}),
        };
    }
    let evidence = &output["error"]["evidence"];
    if tool == CLOSE && evidence["owned_popups"].is_array() {
        return if evidence["owned_popups"]
            .as_array()
            .is_some_and(|list| !list.is_empty())
        {
            json!({"ok":false,"verified":false,"code":"NEEDS_REVIEW","status":"close_prompt_open"})
        } else {
            rejected("RESULT_UNCERTAIN")
        };
    }
    let mut result = rejected("ACTION_FAILED");
    if let Ok(code) =
        serde_json::from_value::<actl_core::ErrorCode>(output["error"]["code"].clone())
    {
        result["actl_code"] = json!(code);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_routes_are_fixed_and_do_not_accept_model_supplied_uris() {
        assert_eq!(settings_uri("设置"), Some("ms-settings:"));
        assert_eq!(settings_uri("Windows SETTINGS"), Some("ms-settings:"));
        assert_eq!(settings_uri("显示设置"), Some("ms-settings:display"));
        assert_eq!(settings_uri("声音设置"), Some("ms-settings:sound"));
        assert_eq!(settings_uri("蓝牙设置"), Some("ms-settings:bluetooth"));
        assert!(matches!(
            target(OPEN, r#"{"app":"声音设置"}"#),
            Some(Target::Settings("ms-settings:sound"))
        ));
        assert_eq!(settings_uri("ms-settings:sound"), None);
        assert!(target(OPEN, r#"{"app":"ms-settings:sound"}"#).is_none());
        assert_eq!(settings_uri("微信设置"), None);
    }

    #[test]
    fn rejects_command_lines_wrong_pids_and_owned_windows() {
        assert!(target(OPEN, r#"{"app":"计算器"}"#).is_some());
        assert!(target(OPEN, r#"{"app":"C:\\Windows\\notepad.exe"}"#).is_none());
        assert!(target(OPEN, r#"{"app":"notepad","args":["file"]}"#).is_none());
        assert!(target(FOCUS, r#"{"hwnd":123,"pid":0}"#).is_none());
        let mut value = json!({"hwnd":123, "pid":44, "title":"Draft", "class":"Notepad"});
        let target = Window { hwnd: 123, pid: 44 };
        assert!(window_matches(&value, &target));
        value["owner_title"] = json!("Draft");
        assert!(!window_matches(&value, &target));
        assert!(!permitted_executable(Path::new(
            r"C:\Windows\System32\cmd.exe"
        )));
        assert!(!permitted_executable(Path::new(
            r"\\server\share\Untrusted.exe"
        )));
    }

    #[test]
    fn distinguishes_posted_close_from_closed_and_redacts_dialog_text() {
        let modal = json!({"ok":false,"error":{"evidence":{"owned_popups":[{"title":"private"}]}}});
        let result = outcome(CLOSE, false, &modal);
        assert_eq!(result["code"], "NEEDS_REVIEW");
        assert!(!result.to_string().contains("private"));
        assert_eq!(outcome(CLOSE, true, &json!({"ok":true}))["verified"], true);
        assert_eq!(outcome(OPEN, true, &json!({"ok":true}))["verified"], false);
    }
}
