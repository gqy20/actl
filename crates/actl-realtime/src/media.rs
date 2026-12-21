use crate::audio;
use std::io::Read;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};

#[derive(Debug)]
pub(crate) struct MediaDiagnostic {
    pub(crate) kind: &'static str,
    pub(crate) status: &'static str,
    pub(crate) detail: String,
}

pub(crate) struct ScreenCaptureResult {
    pub(crate) started: std::time::Instant,
    pub(crate) jpeg: Vec<u8>,
    pub(crate) exit_code: Option<i32>,
    pub(crate) stderr: String,
    pub(crate) error: Option<String>,
}

pub struct MediaCapture {
    pub(crate) screen_enabled: bool,
    pub(crate) audio_rx: audio::Consumer,
    pub(crate) screen_rx: Receiver<ScreenCaptureResult>,
    pub(crate) diagnostic_rx: Receiver<MediaDiagnostic>,
    audio: Option<CaptureWorker>,
    screen: Option<CaptureWorker>,
    audio_tx: audio::Producer,
    screen_tx: SyncSender<ScreenCaptureResult>,
    diagnostic_tx: mpsc::Sender<MediaDiagnostic>,
}

struct CaptureWorker {
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for CaptureWorker {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(worker) = self.thread.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}

fn capture(command: &mut Command, cancelled: &AtomicBool) -> std::io::Result<Output> {
    capture_output(command, cancelled, None)
}

fn capture_output(
    command: &mut Command,
    cancelled: &AtomicBool,
    audio: Option<audio::Producer>,
) -> std::io::Result<Output> {
    use std::time::{Duration, Instant};
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| std::io::Error::other("missing capture pipe"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| std::io::Error::other("missing diagnostics pipe"))?;
    let streaming = audio.is_some();
    let received_pcm = AtomicBool::new(false);
    thread::scope(|scope| {
        let received_pcm = &received_pcm;
        let reader = scope.spawn(move || {
            if let Some(audio) = audio {
                forward_pcm(&mut stdout, &audio, cancelled, received_pcm)?;
                return Ok(Vec::new());
            }
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes).map(|_| bytes)
        });
        let diagnostics = scope.spawn(move || {
            let mut bytes = Vec::new();
            stderr.read_to_end(&mut bytes).map(|_| bytes)
        });
        let started = Instant::now();
        let result = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None)
                    if !cancelled.load(Ordering::Relaxed)
                        && ((streaming && received_pcm.load(Ordering::Relaxed))
                            || started.elapsed() < Duration::from_secs(5)) =>
                {
                    thread::park_timeout(Duration::from_millis(20))
                }
                Ok(None) => break Err(std::io::Error::other("capture cancelled or timed out")),
                Err(error) => break Err(error),
            }
        };
        if result.is_err() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let bytes = reader
            .join()
            .map_err(|_| std::io::Error::other("capture reader exited"))??;
        let stderr = diagnostics
            .join()
            .map_err(|_| std::io::Error::other("diagnostics reader exited"))??;
        Ok(Output {
            status: result?,
            stdout: bytes,
            stderr,
        })
    })
}

fn forward_pcm(
    source: &mut impl Read,
    destination: &audio::Producer,
    cancelled: &AtomicBool,
    received: &AtomicBool,
) -> std::io::Result<()> {
    let mut chunk = [0; 640];
    while !cancelled.load(Ordering::Relaxed) {
        match source.read_exact(&mut chunk) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        }
        received.store(true, Ordering::Relaxed);
        if destination.send(chunk.to_vec()).is_err() {
            break;
        }
    }
    Ok(())
}

pub fn spawn_media_capture() -> Result<MediaCapture, String> {
    spawn_media(true)
}

pub fn spawn_media(screen_enabled: bool) -> Result<MediaCapture, String> {
    let (audio_tx, audio_rx) = audio::queue(150);
    let (screen_tx, screen_rx) = mpsc::sync_channel(2);
    let (diagnostic_tx, diagnostic_rx) = mpsc::channel();
    let mut media = MediaCapture {
        screen_enabled: false,
        audio_rx,
        screen_rx,
        diagnostic_rx,
        audio: None,
        screen: None,
        audio_tx,
        screen_tx,
        diagnostic_tx,
    };
    media.set_mic(true)?;
    media.set_screen(screen_enabled)?;
    Ok(media)
}

impl MediaCapture {
    pub(crate) fn set_mic(&mut self, enabled: bool) -> Result<(), String> {
        if self.audio.is_some() == enabled {
            return Ok(());
        }
        if !enabled {
            self.audio.take();
            return Ok(());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let audio_cancel = Arc::clone(&cancel);
        let audio_tx = self.audio_tx.clone();
        let audio_diagnostic_tx = self.diagnostic_tx.clone();
        let audio_thread = thread::Builder::new()
            .name("actl-realtime-audio".into())
            .spawn(move || {
                let device = std::env::var("ACTL_REALTIME_AUDIO_DEVICE")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
                    .or_else(|| discover_audio_device(&audio_cancel))
                    .unwrap_or_else(|| "default".to_string());
                let _ = audio_diagnostic_tx.send(MediaDiagnostic {
                    kind: "audio_capture",
                    status: "started",
                    detail: "source=directshow".into(),
                });
                if audio_cancel.load(Ordering::Relaxed) {
                    return;
                }
                let result = capture_output(
                    Command::new("ffmpeg").args([
                        "-hide_banner",
                        "-loglevel",
                        "error",
                        "-f",
                        "dshow",
                        "-audio_buffer_size",
                        "50",
                        "-i",
                        &format!("audio={device}"),
                        "-ac",
                        "1",
                        "-ar",
                        "16000",
                        "-f",
                        "s16le",
                        "-flush_packets",
                        "1",
                        "pipe:1",
                    ]),
                    &audio_cancel,
                    Some(audio_tx),
                );
                if !audio_cancel.load(Ordering::Relaxed) {
                    let detail = match result {
                        Ok(output) => format!("exit_code={:?}", output.status.code()),
                        Err(error) => format!(
                            "io_kind={:?};native_code={:?}",
                            error.kind(),
                            error.raw_os_error()
                        ),
                    };
                    let _ = audio_diagnostic_tx.send(MediaDiagnostic {
                        kind: "audio_capture",
                        status: "failed",
                        detail,
                    });
                }
            })
            .map_err(|error| format!("audio capture thread failed: {error}"))?;
        self.audio = Some(CaptureWorker {
            cancel,
            thread: Some(audio_thread),
        });
        Ok(())
    }

    pub(crate) fn set_screen(&mut self, enabled: bool) -> Result<(), String> {
        if self.screen_enabled == enabled {
            return Ok(());
        }
        if !enabled {
            self.screen.take();
            while self.screen_rx.try_recv().is_ok() {}
            self.screen_enabled = false;
            return Ok(());
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let screen_cancel = Arc::clone(&cancel);
        let screen_tx = self.screen_tx.clone();
        let screen_diagnostic_tx = self.diagnostic_tx.clone();
        let screen_thread = thread::Builder::new()
            .name("actl-realtime-screen".into())
            .spawn(move || {
                while !screen_cancel.load(Ordering::Relaxed) {
                    let started = std::time::Instant::now();
                    let output = capture(
                        Command::new("ffmpeg").args([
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
                        ]),
                        &screen_cancel,
                    );
                    let result = match output {
                        Ok(output) => ScreenCaptureResult {
                            started,
                            jpeg: output.stdout,
                            exit_code: output.status.code(),
                            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
                            error: None,
                        },
                        Err(error) => ScreenCaptureResult {
                            started,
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
                            "bytes={};exit_code={:?}",
                            result.jpeg.len(),
                            result.exit_code
                        ),
                    });
                    if matches!(
                        screen_tx.try_send(result),
                        Err(mpsc::TrySendError::Disconnected(_))
                    ) {
                        break;
                    }
                    let elapsed = started.elapsed();
                    if elapsed < std::time::Duration::from_millis(1000) {
                        thread::park_timeout(std::time::Duration::from_millis(1000) - elapsed);
                    }
                }
            })
            .map_err(|error| format!("screen capture thread failed: {error}"))?;
        self.screen = Some(CaptureWorker {
            cancel,
            thread: Some(screen_thread),
        });
        self.screen_enabled = true;
        Ok(())
    }
}

fn discover_audio_device(cancelled: &AtomicBool) -> Option<String> {
    let output = capture(
        Command::new("ffmpeg").args([
            "-hide_banner",
            "-list_devices",
            "true",
            "-f",
            "dshow",
            "-i",
            "dummy",
        ]),
        cancelled,
    )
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

#[cfg(test)]
pub(crate) fn test_capture() -> (MediaCapture, audio::Producer) {
    let (audio_tx, audio_rx) = audio::queue(150);
    let (screen_tx, screen_rx) = mpsc::sync_channel(2);
    let (diagnostic_tx, diagnostic_rx) = mpsc::channel();
    (
        MediaCapture {
            screen_enabled: false,
            audio_rx,
            screen_rx,
            diagnostic_rx,
            audio: None,
            screen: None,
            audio_tx: audio_tx.clone(),
            screen_tx,
            diagnostic_tx,
        },
        audio_tx,
    )
}

#[cfg(test)]
pub(crate) fn test_screen_capture() -> (MediaCapture, SyncSender<ScreenCaptureResult>) {
    let (mut media, _) = test_capture();
    media.screen_enabled = true;
    let screen = media.screen_tx.clone();
    (media, screen)
}

#[cfg(test)]
mod streaming_tests {
    use super::*;

    #[test]
    fn pcm_forwarding_preserves_whole_chunks_without_blocking_on_backlog() {
        let (tx, rx) = audio::queue(1);
        let received = AtomicBool::new(false);
        forward_pcm(
            &mut [4; 1281].as_slice(),
            &tx,
            &AtomicBool::new(false),
            &received,
        )
        .unwrap();
        assert!(received.load(Ordering::Relaxed));
        let drops = rx.take_drops().unwrap();
        assert_eq!(drops["dropped_ms"], 20);
        assert_eq!(drops["dropped_ranges"][0]["first_chunk"], 2);
        assert_eq!(drops["dropped_ranges"][0]["last_chunk"], 2);
        assert!(drops["dropped_ranges"][0]["first_capture_elapsed_ms"].is_u64());
        assert_eq!(rx.pop().unwrap().pcm, vec![4; 640]);
        assert!(rx.pop().is_none());
        forward_pcm(
            &mut [4; 640].as_slice(),
            &tx,
            &AtomicBool::new(true),
            &received,
        )
        .unwrap();
        assert!(rx.pop().is_none());
    }
}
