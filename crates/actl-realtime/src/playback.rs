use base64::{Engine, engine::general_purpose::STANDARD};
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{SyncSender, sync_channel};

pub(super) struct Playback {
    child: Child,
    queue: Option<SyncSender<Vec<u8>>>,
    writer: Option<std::thread::JoinHandle<()>>,
}

impl Playback {
    pub(super) fn start() -> Result<Self, String> {
        let mut command = Command::new("ffplay");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x08000000);
        }
        let mut player = Self {
            child: command
                .args([
                    "-nodisp",
                    "-autoexit",
                    "-loglevel",
                    "error",
                    "-f",
                    "s16le",
                    "-ar",
                    "24000",
                    "-ch_layout",
                    "mono",
                    "-i",
                    "pipe:0",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|error| format!("ffplay unavailable: {error}"))?,
            queue: None,
            writer: None,
        };
        let mut pipe = player.child.stdin.take().ok_or("missing playback pipe")?;
        let (tx, rx) = sync_channel::<Vec<u8>>(64);
        player.writer = Some(
            std::thread::Builder::new()
                .name("actl-realtime-playback".into())
                .spawn(move || {
                    for pcm in rx {
                        if pipe.write_all(&pcm).is_err() {
                            break;
                        }
                    }
                })
                .map_err(|error| error.to_string())?,
        );
        player.queue = Some(tx);
        Ok(player)
    }

    pub(super) fn enqueue(&self, delta: &str) -> Result<(), String> {
        if delta.len() > 256 * 1024 {
            return Err("oversize audio delta".into());
        }
        let samples = STANDARD.decode(delta).map_err(|_| "invalid PCM encoding")?;
        self.queue
            .as_ref()
            .ok_or("playback already ended")?
            .try_send(samples)
            .map_err(|error| error.to_string())
    }

    pub(super) fn finish(&mut self) {
        self.queue.take();
    }

    pub(super) fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.finish();
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(writer) = self.writer.take() {
            let _ = writer.join();
        }
    }
}
