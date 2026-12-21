use serde_json::{Value, json};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

pub(super) const CHUNK_MS: u64 = 20;

pub(super) struct Chunk {
    pub index: u64,
    pub captured: Instant,
    capture_elapsed_ms: u64,
    pub pcm: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Coverage {
    captured: u64,
    queued: u64,
    peak: u64,
    dropped: u64,
    dropped_total: u64,
    runs: Vec<DropRun>,
    omitted: u64,
}

#[derive(serde::Serialize)]
struct DropRun {
    first_chunk: u64,
    last_chunk: u64,
    first_capture_elapsed_ms: u64,
    last_capture_elapsed_ms: u64,
}

#[derive(Clone)]
pub(super) struct Producer {
    tx: mpsc::SyncSender<Chunk>,
    clock: Instant,
    coverage: Arc<Mutex<Coverage>>,
}

pub(super) struct Consumer {
    rx: mpsc::Receiver<Chunk>,
    clock_unix_ms: u64,
    coverage: Arc<Mutex<Coverage>>,
}

pub(super) fn queue(capacity: usize) -> (Producer, Consumer) {
    let (tx, rx) = mpsc::sync_channel(capacity);
    let coverage = Arc::new(Mutex::new(Coverage::default()));
    (
        Producer {
            tx,
            clock: Instant::now(),
            coverage: coverage.clone(),
        },
        Consumer {
            rx,
            clock_unix_ms: actl_core::state::unix_ms(),
            coverage,
        },
    )
}

impl Producer {
    pub(super) fn send(&self, pcm: Vec<u8>) -> Result<(), ()> {
        let mut state = self.coverage.lock().map_err(|_| ())?;
        state.captured += 1;
        let index = state.captured;
        let capture_elapsed_ms = super::audit::ms(self.clock);
        match self.tx.try_send(Chunk {
            index,
            pcm,
            captured: Instant::now(),
            capture_elapsed_ms,
        }) {
            Ok(()) => {
                state.queued += 1;
                state.peak = state.peak.max(state.queued);
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return Err(()),
            Err(mpsc::TrySendError::Full(_)) => state.drop_chunk(index, capture_elapsed_ms),
        }
        Ok(())
    }
}

impl Coverage {
    fn drop_chunk(&mut self, index: u64, capture_elapsed_ms: u64) {
        self.dropped += 1;
        self.dropped_total += 1;
        if let Some(run) = self
            .runs
            .last_mut()
            .filter(|run| run.last_chunk + 1 == index)
        {
            run.last_chunk = index;
            run.last_capture_elapsed_ms = capture_elapsed_ms;
        } else if self.runs.len() < 64 {
            self.runs.push(DropRun {
                first_chunk: index,
                last_chunk: index,
                first_capture_elapsed_ms: capture_elapsed_ms,
                last_capture_elapsed_ms: capture_elapsed_ms,
            });
        } else {
            self.omitted += 1;
        }
    }
}

impl Consumer {
    pub(super) fn pop(&self) -> Option<Chunk> {
        let mut state = self.coverage.lock().ok()?;
        let chunk = self.rx.try_recv().ok()?;
        state.queued -= 1;
        Some(chunk)
    }

    pub(super) fn discard(&self) -> Value {
        let mut first = None;
        let mut last = None;
        let mut count = 0;
        while let Some(chunk) = self.pop() {
            first.get_or_insert(chunk.index);
            last = Some(chunk.index);
            count += 1;
        }
        json!({"first_chunk":first, "last_chunk":last, "discarded_chunks":count})
    }

    pub(super) fn totals(&self) -> Value {
        self.coverage.lock().ok().map_or(Value::Null, |s| {
            json!({"captured_chunks":s.captured, "queued_chunks":s.queued, "queue_peak_chunks":s.peak, "dropped_chunks_session":s.dropped_total})
        })
    }

    pub(super) fn take_drops(&self) -> Option<Value> {
        let mut state = self.coverage.lock().ok()?;
        if state.dropped == 0 {
            return None;
        }
        let dropped = std::mem::take(&mut state.dropped);
        Some(json!({
            "dropped_chunks":dropped, "dropped_ms":dropped * CHUNK_MS,
            "dropped_ranges":std::mem::take(&mut state.runs),
            "capture_clock_unix_ms":self.clock_unix_ms,
            "unlisted_chunks":std::mem::take(&mut state.omitted)
        }))
    }
}

#[derive(Default)]
pub(super) struct SentAudio {
    total: u64,
    sent: u64,
    first: Option<u64>,
    last: Option<u64>,
    first_capture_ms: Option<u64>,
    last_capture_ms: Option<u64>,
    max_wait_ms: u64,
    max_session_wait_ms: u64,
}

impl SentAudio {
    pub(super) fn mark_sent(&mut self, chunk: &Chunk, wait_ms: u64) {
        self.total += 1;
        self.sent += 1;
        self.first.get_or_insert(chunk.index);
        self.last = Some(chunk.index);
        self.first_capture_ms
            .get_or_insert(chunk.capture_elapsed_ms);
        self.last_capture_ms = Some(chunk.capture_elapsed_ms);
        self.max_wait_ms = self.max_wait_ms.max(wait_ms);
        self.max_session_wait_ms = self.max_session_wait_ms.max(wait_ms);
    }

    pub(super) fn boundary(&mut self, audio: &Consumer) -> Value {
        let result = json!({
            "first_chunk":self.first.take(), "last_chunk":self.last.take(),
            "capture_clock_unix_ms":audio.clock_unix_ms,
            "first_capture_elapsed_ms":self.first_capture_ms.take(), "last_capture_elapsed_ms":self.last_capture_ms.take(),
            "sent_chunks":std::mem::take(&mut self.sent),
            "sent_chunks_session":self.total,
            "queue_wait_max_ms":std::mem::take(&mut self.max_wait_ms),
            "queue_wait_session_max_ms":self.max_session_wait_ms,
            "capture":audio.totals()
        });
        result
    }
}
