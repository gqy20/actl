use super::*;
use actl_core::state::SignalPaths;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const TOOL: &str = "actl_notepad_write";
const MAX_CHARS: usize = 2000;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    text: String,
}

fn draft(arguments: &str) -> Option<Draft> {
    let draft: Draft = serde_json::from_str(arguments).ok()?;
    (!draft.text.trim().is_empty()
        && draft.text.chars().count() <= MAX_CHARS
        && !draft
            .text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')))
    .then_some(draft)
}

pub fn schema() -> Value {
    json!({"type":"function","function":{
        "name":TOOL,
        "description":"Write one draft into the locally bound blank Notepad document. Only use on an explicit user request to write now. Use only the user's requested text. Never retry or claim success without verified=true.",
        "parameters":{"type":"object","properties":{"text":{"type":"string","minLength":1,"maxLength":MAX_CHARS}},"required":["text"],"additionalProperties":false}
    }})
}

pub struct NotepadTrial {
    bin: std::path::PathBuf,
    hwnd: String,
    app: String,
    pid: u64,
    snapshot: String,
    editor: String,
    generation: String,
}

impl NotepadTrial {
    pub fn bind(hwnd: &str) -> Result<Self, String> {
        let parsed = if let Some(hex) = hwnd.strip_prefix("0x").or_else(|| hwnd.strip_prefix("0X"))
        {
            usize::from_str_radix(hex, 16)
        } else {
            hwnd.parse::<usize>()
        };
        let hwnd = parsed
            .ok()
            .filter(|handle| *handle > 0 && *handle <= isize::MAX as usize)
            .ok_or("ACTL_REALTIME_NOTEPAD_HWND must be a decimal or hexadecimal window handle")?
            .to_string();
        let bin = env::current_exe()
            .map_err(|error| format!("resolve Realtime executable: {error}"))?
            .with_file_name("actl.exe");
        let paths = SignalPaths::default();
        let generation = paths
            .execution_generation()
            .map_err(|error| error.to_string())?;
        if paths.stop_requested() {
            return Err("Notepad trial requires a ready desktop execution state".into());
        }
        let app = format!("hwnd:{hwnd}");
        let windows = read(&bin, &["list-windows", "--native", "--hwnd", &hwnd])?;
        let pid = notepad_window(&windows)
            .and_then(|window| window["pid"].as_u64())
            .ok_or("target must be an open, visible Notepad window")?;
        let snapshot = read(&bin, &["snapshot", "--hwnd", &hwnd, "--view", "content"])?;
        let (snapshot, editor) = editor_binding(&snapshot, pid)
            .ok_or("Notepad did not expose exactly one readable document")?;
        let value = read(
            &bin,
            &[
                "get",
                editor,
                "--property",
                "value",
                "--app",
                &app,
                "--snapshot",
                snapshot,
            ],
        )?;
        if !empty_value(&value) {
            return Err("the bound Notepad document must have a readable, empty value".into());
        }
        Ok(Self {
            bin,
            hwnd,
            app,
            pid,
            snapshot: snapshot.into(),
            editor: editor.into(),
            generation,
        })
    }

    fn write(&self, text: &str, session_id: &str, cancelled: &AtomicBool) -> Value {
        let paths = SignalPaths::default();
        let interrupted = || {
            cancelled.load(Ordering::Acquire)
                || paths.stop_requested()
                || paths
                    .read_realtime_control(session_id)
                    .is_some_and(|control| {
                        matches!(control.command.as_str(), "pause" | "takeover" | "stop")
                    })
        };
        if interrupted() || paths.execution_generation().ok().as_deref() != Some(&self.generation) {
            return rejected("ABORTED");
        }
        let windows = match read(
            &self.bin,
            &["list-windows", "--native", "--hwnd", &self.hwnd],
        ) {
            Ok(windows) => windows,
            Err(_) => return rejected("TARGET_UNAVAILABLE"),
        };
        if foreground_notepad(&windows) != Some(self.pid) {
            return rejected("TARGET_CHANGED");
        }
        if interrupted() {
            return rejected("ABORTED");
        }
        let verify = format!("--verify-value={text}");
        let mut command = local_actl(&self.bin);
        command
            .args([
                "type",
                "--app",
                &self.app,
                "--snapshot",
                &self.snapshot,
                "--require-empty",
                "--paste",
                &verify,
                &self.editor,
                "--",
                text,
            ])
            .env("ACTL_EXECUTION_GENERATION", &self.generation)
            .env("ACTL_TASK_ID", session_id);
        match run_local(command, interrupted) {
            Ok((status, value)) => write_result(status, Some(value)),
            Err("RESULT_UNCERTAIN") => rejected("WRITE_UNCERTAIN"),
            Err(code) => rejected(code),
        }
    }
}

pub(crate) fn run_local(
    command: Command,
    interrupted: impl Fn() -> bool,
) -> Result<(bool, Value), &'static str> {
    run_local_with_control(command, interrupted, false)
}

pub(crate) fn run_cancellable_local(
    command: Command,
    interrupted: impl Fn() -> bool,
) -> Result<(bool, Value), &'static str> {
    run_local_with_control(command, interrupted, true)
}

fn run_local_with_control(
    mut command: Command,
    interrupted: impl Fn() -> bool,
    cooperative: bool,
) -> Result<(bool, Value), &'static str> {
    if interrupted() {
        return Err("ABORTED");
    }
    command.stdin(if cooperative {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    if cooperative {
        command.env("ACTL_REALTIME_CANCEL_STDIN", "1");
    }
    let Ok(mut child) = command.stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
        return Err("LOCAL_LAUNCH_FAILED");
    };
    let mut control = child.stdin.take();
    let stdout = child.stdout.take();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout?.take(128 * 1024).read_to_end(&mut bytes).ok()?;
        serde_json::from_slice::<Value>(&bytes).ok()
    });
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return reader
                    .join()
                    .ok()
                    .flatten()
                    .map(|value| (status.success(), value))
                    .ok_or("RESULT_UNCERTAIN");
            }
            Ok(None) if Instant::now() < deadline && (cooperative || !interrupted()) => {
                if cooperative && interrupted() {
                    drop(control.take());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("RESULT_UNCERTAIN");
            }
        }
    }
}

pub(crate) fn local_actl(bin: &std::path::Path) -> Command {
    let mut command = Command::new(bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    command
}

fn read(bin: &std::path::Path, args: &[&str]) -> Result<Value, String> {
    let output = local_actl(bin)
        .args(args)
        .output()
        .map_err(|e| format!("launch local ACTL: {e}"))?;
    let value: Value =
        serde_json::from_slice(&output.stdout).map_err(|_| "local ACTL returned invalid JSON")?;
    if output.status.success() && value["ok"] == true {
        Ok(value)
    } else {
        Err(format!(
            "local ACTL observation failed ({})",
            value["error"]["code"].as_str().unwrap_or("UNKNOWN")
        ))
    }
}

fn notepad_window(windows: &Value) -> Option<&Value> {
    let [window] = windows["data"]["windows"].as_array()?.as_slice() else {
        return None;
    };
    (window["class"] == "Notepad" && window["minimized"] != true && window["visible"] != false)
        .then_some(window)
}

fn foreground_notepad(windows: &Value) -> Option<u64> {
    notepad_window(windows)
        .filter(|window| window["foreground"] == true)
        .and_then(|window| window["pid"].as_u64())
}

fn editor_binding(value: &Value, pid: u64) -> Option<(&str, &str)> {
    let data = &value["data"];
    if data["truncated"] != false
        || data["window"]["class"] != "Notepad"
        || data["window"]["pid"] != pid
    {
        return None;
    }
    let mut docs = data["elements"]
        .as_array()?
        .iter()
        .filter(|element| element["role"] == "Document");
    let editor = docs.next()?["ref"].as_str()?;
    docs.next()
        .is_none()
        .then_some((value["snapshot_id"].as_str()?, editor))
}

fn empty_value(value: &Value) -> bool {
    value["data"]["properties"]["value"] == ""
}

pub(crate) fn rejected(code: &str) -> Value {
    json!({"ok":false,"verified":false,"code":code})
}

fn write_result(success: bool, envelope: Option<Value>) -> Value {
    let Some(value) = envelope else {
        return rejected("WRITE_UNCERTAIN");
    };
    if success
        && value["ok"] == true
        && value["data"]["value_verified"] == true
        && value["data"]["stopped_early"] == false
        && value["data"]["delivered"]
            .as_u64()
            .is_some_and(|n| n > 0 && value["data"]["chars"] == n)
    {
        return json!({"ok":true,"verified":true});
    }
    let mut result = rejected("WRITE_UNCERTAIN");
    if let Ok(code) = serde_json::from_value::<actl_core::ErrorCode>(value["error"]["code"].clone())
    {
        result["actl_code"] = json!(code);
    }
    result
}

pub(crate) struct PendingWrite {
    call_id: String,
    pub(crate) tool: &'static str,
    started: Instant,
    cancel: Arc<AtomicBool>,
    cancelled_ms: AtomicU64,
    worker: Option<std::thread::JoinHandle<Value>>,
}

impl PendingWrite {
    pub(crate) fn cancel(&self) {
        let _ = self.cancelled_ms.compare_exchange(
            0,
            actl_core::state::unix_ms(),
            Ordering::AcqRel,
            Ordering::Relaxed,
        );
        self.cancel.store(true, Ordering::Release);
    }

    pub(crate) fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }
    pub(crate) fn spawn(
        call_id: &str,
        tool: &'static str,
        work: impl FnOnce(&AtomicBool) -> Value + Send + 'static,
    ) -> Self {
        let started = Instant::now();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&cancel);
        let worker = std::thread::spawn(move || work(&cancelled));
        Self {
            call_id: call_id.into(),
            tool,
            started,
            cancel,
            cancelled_ms: AtomicU64::new(0),
            worker: Some(worker),
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
    }

    fn finish_worker(&mut self) -> Value {
        self.worker
            .take()
            .and_then(|worker| worker.join().ok())
            .unwrap_or_else(|| rejected("WRITE_UNCERTAIN"))
    }

    pub(crate) fn complete(
        mut self,
        cancelled: bool,
        display: &mut RealtimeDisplayPublisher,
    ) -> Value {
        if cancelled {
            self.cancel();
        }
        let result = self.finish_worker();
        let cancelled_ms = self.cancelled_ms.load(Ordering::Acquire);
        let stop_latency_ms =
            (cancelled_ms != 0).then(|| actl_core::state::unix_ms().saturating_sub(cancelled_ms));
        let summary = json!({"ok":result["ok"],"verified":result["verified"],"code":result["code"],"status":result["status"],
            "steps":result["steps"],"cancel_latency_ms":stop_latency_ms});
        display.audit(
            if result["verified"] == true {
                "verified"
            } else if result["ok"] == true {
                "delivered"
            } else {
                "failed"
            },
            if self.tool == TOOL {
                "notepad_write"
            } else {
                self.tool
            },
            Some(&summary.to_string()),
            AuditMetrics {
                latency_ms: self.started.elapsed().as_millis() as u64,
                ..Default::default()
            },
        );
        function_call_output(&self.call_id, result)
    }
}

impl Drop for PendingWrite {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(crate) fn start(
    event: &Value,
    trial: &mut Option<NotepadTrial>,
    session_id: Option<&str>,
) -> Result<Result<PendingWrite, Value>, String> {
    let call_id = event["call_id"]
        .as_str()
        .ok_or("Notepad tool call is missing call_id")?;
    let Some(draft) = event["arguments"].as_str().and_then(draft) else {
        return Ok(Err(function_call_output(call_id, rejected("PROTOCOL"))));
    };
    let (Some(target), Some(session_id)) = (trial.take(), session_id) else {
        return Ok(Err(function_call_output(
            call_id,
            rejected("NOTEPAD_TRIAL_UNAVAILABLE"),
        )));
    };
    let session_id = session_id.to_owned();
    Ok(Ok(PendingWrite::spawn(call_id, TOOL, move |cancelled| {
        target.write(&draft.text, &session_id, cancelled)
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_cannot_supply_target_or_instructions_as_fields() {
        assert!(draft(r#"{"text":"--literal\n第二行"}"#).is_some());
        assert!(draft(r#"{"text":"x","hwnd":42}"#).is_none());
        assert!(draft(r#"{"text":"x","text":"y"}"#).is_none());
        assert!(draft(r#"{"text":"\u0000"}"#).is_none());
        assert!(draft(&json!({"text":"你".repeat(MAX_CHARS + 1)}).to_string()).is_none());
    }

    #[test]
    fn target_identity_and_value_are_fail_closed() {
        let mut native =
            json!({"data":{"windows":[{"class":"Notepad","pid":42,"foreground":true}]}});
        assert_eq!(foreground_notepad(&native), Some(42));
        native["data"]["windows"][0]["foreground"] = json!(false);
        assert!(notepad_window(&native).is_some());
        assert_eq!(foreground_notepad(&native), None);
        let mut snapshot = json!({"snapshot_id":"s1","data":{"window":{"class":"Notepad","pid":42},
            "truncated":false,"elements":[{"role":"Document","ref":"@e1"}]}});
        assert_eq!(editor_binding(&snapshot, 42), Some(("s1", "@e1")));
        assert_eq!(editor_binding(&snapshot, 43), None);
        snapshot["data"]["truncated"] = json!(true);
        assert_eq!(editor_binding(&snapshot, 42), None);
        assert!(empty_value(&json!({"data":{"properties":{"value":""}}})));
        assert!(!empty_value(&json!({"data":{"properties":{}}})));
    }

    #[test]
    fn only_verified_complete_delivery_is_returned_and_no_text_is_echoed() {
        let ok = json!({"ok":true,"data":{"value_verified":true,"stopped_early":false,"delivered":5,"chars":5}});
        assert_eq!(
            write_result(true, Some(ok)),
            json!({"ok":true,"verified":true})
        );
        let failed = json!({"ok":false,"error":{"code":"ASSERTION_FAILED","evidence":{"actual":"private","expected":"secret"}}});
        assert_eq!(
            write_result(false, Some(failed)),
            json!({"ok":false,"verified":false,"code":"WRITE_UNCERTAIN","actl_code":"ASSERTION_FAILED"})
        );
        let output = start(
            &json!({"call_id":"c1","arguments":"{\"text\":\"test\"}"}),
            &mut None,
            None,
        )
        .unwrap()
        .err()
        .expect("unbound tool must be rejected");
        assert_eq!(output["item"]["call_id"], "c1");
        assert_eq!(
            output["item"]["output"],
            rejected("NOTEPAD_TRIAL_UNAVAILABLE").to_string()
        );
    }
}
