use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};

#[derive(Debug)]
pub(crate) struct MediaDiagnostic {
    pub(crate) kind: &'static str,
    pub(crate) status: &'static str,
    pub(crate) detail: String,
}

pub(crate) struct ScreenCaptureResult {
    pub(crate) jpeg: Vec<u8>,
    pub(crate) exit_code: Option<i32>,
    pub(crate) stderr: String,
    pub(crate) error: Option<String>,
}

pub struct MediaCapture {
    pub(crate) audio_rx: Receiver<Vec<u8>>,
    pub(crate) screen_rx: Receiver<ScreenCaptureResult>,
    pub(crate) diagnostic_rx: Receiver<MediaDiagnostic>,
    _audio_thread: JoinHandle<()>,
    _screen_thread: JoinHandle<()>,
}

pub fn spawn_media_capture() -> Result<MediaCapture, String> {
    let (audio_tx, audio_rx) = mpsc::channel();
    let (screen_tx, screen_rx) = mpsc::channel();
    let (diagnostic_tx, diagnostic_rx) = mpsc::channel();
    let audio_diagnostic_tx = diagnostic_tx.clone();
    let audio_thread = thread::Builder::new()
        .name("actl-realtime-audio".into())
        .spawn(move || {
            let device = std::env::var("ACTL_REALTIME_AUDIO_DEVICE")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .or_else(discover_audio_device)
                .unwrap_or_else(|| "default".to_string());
            let _ = audio_diagnostic_tx.send(MediaDiagnostic {
                kind: "audio_capture",
                status: "started",
                detail: format!("device={device}"),
            });
            let mut audio_batches = 0_u64;
            loop {
                let output = Command::new("ffmpeg")
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        "dshow",
                        "-i",
                        &format!("audio={device}"),
                        "-t",
                        "1",
                        "-ac",
                        "1",
                        "-ar",
                        "16000",
                        "-f",
                        "s16le",
                        "pipe:1",
                    ])
                    .stderr(Stdio::null())
                    .output();
                let Ok(output) = output else {
                    let _ = audio_diagnostic_tx.send(MediaDiagnostic {
                        kind: "audio_capture",
                        status: "failed",
                        detail: "ffmpeg_spawn_failed".into(),
                    });
                    return;
                };
                if !output.status.success() {
                    let _ = audio_diagnostic_tx.send(MediaDiagnostic {
                        kind: "audio_capture",
                        status: "failed",
                        detail: format!(
                            "exit_code={};stderr={}",
                            output.status.code().unwrap_or(-1),
                            String::from_utf8_lossy(&output.stderr).trim()
                        ),
                    });
                    return;
                }
                audio_batches = audio_batches.saturating_add(1);
                if audio_batches == 1 || audio_batches.is_multiple_of(10) {
                    let _ = audio_diagnostic_tx.send(MediaDiagnostic {
                        kind: "audio_capture",
                        status: "captured",
                        detail: format!("bytes={};batches={audio_batches}", output.stdout.len()),
                    });
                }
                for chunk in output.stdout.chunks(640) {
                    if audio_tx.send(chunk.to_vec()).is_err() {
                        return;
                    }
                }
                if output.stdout.is_empty() {
                    let _ = audio_diagnostic_tx.send(MediaDiagnostic {
                        kind: "audio_capture",
                        status: "stopped",
                        detail: "empty_audio_output".into(),
                    });
                    break;
                }
            }
        })
        .map_err(|error| format!("audio capture thread failed: {error}"))?;
    let screen_diagnostic_tx = diagnostic_tx;
    let screen_thread = thread::Builder::new()
        .name("actl-realtime-screen".into())
        .spawn(move || {
            loop {
                let started = std::time::Instant::now();
                let output = Command::new("ffmpeg")
                    .args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        "gdigrab",
                        "-framerate",
                        "1",
                        "-i",
                        "desktop",
                        "-frames:v",
                        "1",
                        "-vf",
                        "scale=1280:-2",
                        "-f",
                        "image2pipe",
                        "-vcodec",
                        "mjpeg",
                        "-q:v",
                        "8",
                        "pipe:1",
                    ])
                    .stderr(Stdio::null())
                    .output();
                let result = match output {
                    Ok(output) => ScreenCaptureResult {
                        jpeg: output.stdout,
                        exit_code: output.status.code(),
                        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                        error: None,
                    },
                    Err(error) => ScreenCaptureResult {
                        jpeg: Vec::new(),
                        exit_code: None,
                        stderr: String::new(),
                        error: Some(error.to_string()),
                    },
                };
                let _ = screen_diagnostic_tx.send(MediaDiagnostic {
                    kind: "screen_capture",
                    status: if result.jpeg.is_empty() {
                        "failed"
                    } else {
                        "captured"
                    },
                    detail: format!(
                        "bytes={};exit_code={};stderr={};error={}",
                        result.jpeg.len(),
                        result.exit_code.unwrap_or(-1),
                        result.stderr.clone(),
                        result.error.clone().unwrap_or_default()
                    ),
                });
                if screen_tx.send(result).is_err() {
                    break;
                }
                let elapsed = started.elapsed();
                if elapsed < std::time::Duration::from_millis(1000) {
                    thread::sleep(std::time::Duration::from_millis(1000) - elapsed);
                }
            }
        })
        .map_err(|error| format!("screen capture thread failed: {error}"))?;
    Ok(MediaCapture {
        audio_rx,
        screen_rx,
        diagnostic_rx,
        _audio_thread: audio_thread,
        _screen_thread: screen_thread,
    })
}

fn discover_audio_device() -> Option<String> {
    let output = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ])
        .output()
        .ok()?;
    parse_audio_device(&String::from_utf8_lossy(&output.stderr))
}

pub(crate) fn parse_audio_device(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let marker = " (audio)";
        let end = line.find(marker)?;
        let prefix = &line[..end];
        let start = prefix.find('"')?;
        let quoted = &prefix[start + 1..];
        let name_end = quoted.find('"')?;
        let name = &quoted[..name_end];
        (!name.trim().is_empty()).then(|| name.to_string())
    })
}
