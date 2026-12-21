use super::RealtimeDisplayPublisher;
use actl_core::realtime::{REALTIME_AUDIT_SCHEMA_VERSION, RealtimeAuditRecord};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::Write;
use std::time::{Duration, Instant};

const CORRELATION_LIMIT: usize = 128;

pub(super) fn ms(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

pub(super) fn identifier(value: Option<&str>) -> Option<&str> {
    value.filter(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
    })
}

#[derive(Default)]
pub(super) struct AuditMetrics {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub latency_ms: u64,
}

#[derive(Clone)]
struct Segment {
    id: u64,
    commit_event_id: String,
    committed: Instant,
    first_transcript: bool,
}

struct Request {
    id: u64,
    started: Instant,
    segment_ids: Vec<u64>,
    segment_count: usize,
    last_user_commit: Option<Instant>,
    text_id: Option<String>,
    continuation: Option<Value>,
    response_id: Option<String>,
    first_output: bool,
    cancel_requested: Option<Instant>,
}

pub(super) struct Audit {
    file: Option<File>,
    retry_after: Option<Instant>,
    started: Instant,
    seq: u64,
    next_segment: u64,
    next_request: u64,
    awaiting_ack: VecDeque<Segment>,
    ack_desynced: bool,
    item_segments: BTreeMap<String, Segment>,
    response_segments: Vec<Segment>,
    response_segment_count: usize,
    last_user_commit: Option<Instant>,
    pending_text_id: Option<String>,
    request: Option<Request>,
    continuation: Option<Value>,
    event_counts: BTreeMap<String, u64>,
    response_counts: BTreeMap<String, u64>,
    pub verbose: bool,
}

impl Default for Audit {
    fn default() -> Self {
        Self {
            file: None,
            retry_after: None,
            started: Instant::now(),
            seq: 0,
            next_segment: 0,
            next_request: 0,
            awaiting_ack: VecDeque::new(),
            ack_desynced: false,
            item_segments: BTreeMap::new(),
            response_segments: Vec::new(),
            response_segment_count: 0,
            last_user_commit: None,
            pending_text_id: None,
            request: None,
            continuation: None,
            event_counts: BTreeMap::new(),
            response_counts: BTreeMap::new(),
            verbose: std::env::var("ACTL_REALTIME_AUDIT_VERBOSE").is_ok_and(|v| v == "1"),
        }
    }
}

impl RealtimeDisplayPublisher {
    pub(super) fn audit(
        &mut self,
        status: &str,
        kind: &str,
        detail: Option<&str>,
        metrics: AuditMetrics,
    ) {
        self.record(kind, status, Value::Null, Value::Null, detail, metrics);
    }

    pub(super) fn record(
        &mut self,
        kind: &str,
        status: &str,
        links: Value,
        data: Value,
        detail: Option<&str>,
        metrics: AuditMetrics,
    ) {
        self.audit.seq += 1;
        let record = RealtimeAuditRecord {
            schema_version: REALTIME_AUDIT_SCHEMA_VERSION,
            session_id: self.state.session_id.clone(),
            seq: self.audit.seq,
            timestamp_ms: actl_core::state::unix_ms(),
            elapsed_ms: ms(self.audit.started),
            kind: kind.into(),
            status: status.into(),
            detail: detail.map(str::to_owned),
            input_tokens: metrics.input_tokens,
            output_tokens: metrics.output_tokens,
            total_tokens: metrics.total_tokens,
            latency_ms: metrics.latency_ms,
            links,
            data,
        };
        if matches!(
            kind,
            "audio_buffer"
                | "response_request"
                | "tool_call"
                | "tool_result"
                | "session_control"
                | "voice_stop"
        ) {
            let timeline = &mut self.state.audit_timeline;
            if timeline.len() >= 12 {
                timeline.remove(0);
            }
            timeline.push(format!(
                "+{} ms  #{}  {} / {}",
                record.elapsed_ms, record.seq, kind, status
            ));
        }
        actl_core::trace::detail(
            "realtime.event",
            &json!({
                "session_id":record.session_id, "seq":record.seq, "kind":record.kind, "status":record.status,
                "elapsed_ms":record.elapsed_ms, "links":record.links,
            }),
        );
        if self.audit.retry_after.is_some_and(|at| Instant::now() < at) {
            self.state.audit_write_failures += 1;
            return;
        }
        let write = (|| -> std::io::Result<()> {
            if self.audit.file.is_none() {
                self.audit.file = Some(self.paths.open_realtime_audit()?);
            }
            let file = self
                .audit
                .file
                .as_mut()
                .ok_or_else(|| std::io::Error::other("audit file unavailable"))?;
            let mut line = serde_json::to_vec(&record)?;
            line.push(b'\n');
            file.write_all(&line)
        })();
        if let Err(error) = write {
            self.audit.file = None;
            self.audit.retry_after = Some(Instant::now() + Duration::from_secs(2));
            self.state.audit_write_failures += 1;
            self.heartbeat();
            eprintln!("[actl-realtime] realtime audit unavailable: {error}");
        }
    }

    pub(super) fn commit_audit(
        &mut self,
        commit_event_id: String,
        reason: &str,
        data: Value,
        speech: bool,
    ) {
        self.audit.next_segment += 1;
        let segment = Segment {
            id: self.audit.next_segment,
            commit_event_id,
            committed: Instant::now(),
            first_transcript: false,
        };
        if self.audit.awaiting_ack.len() == CORRELATION_LIMIT {
            // Dropping a pending entry would shift FIFO acknowledgements onto the wrong audio.
            self.audit.awaiting_ack.clear();
            self.audit.ack_desynced = true;
            self.audit(
                "lost",
                "audio_commit_correlation",
                Some("pending_ack_limit"),
                AuditMetrics::default(),
            );
        }
        if !self.audit.ack_desynced {
            self.audit.awaiting_ack.push_back(segment.clone());
        }
        if speech {
            self.audit.last_user_commit = Some(segment.committed);
        }
        self.audit.response_segment_count += 1;
        if self.audit.response_segments.len() < CORRELATION_LIMIT {
            self.audit.response_segments.push(segment.clone());
        }
        self.record(
            "audio_buffer",
            "committed",
            json!({"segment_id":segment.id, "commit_event_id":segment.commit_event_id}),
            data,
            Some(reason),
            AuditMetrics::default(),
        );
    }

    pub(super) fn request_pending(&self) -> bool {
        self.audit.request.is_some()
    }

    pub(crate) fn text_submitted(&mut self, id: &str, bytes: usize) {
        self.audit.last_user_commit = Some(Instant::now());
        self.audit.pending_text_id = Some(id.to_owned());
        self.record(
            "text_input",
            "submitted",
            json!({"text_id":id}),
            json!({"bytes":bytes}),
            None,
            AuditMetrics::default(),
        );
    }

    pub fn mark_request(&mut self) {
        self.audit.next_request += 1;
        self.audit.request = Some(Request {
            id: self.audit.next_request,
            started: Instant::now(),
            segment_ids: self
                .audit
                .response_segments
                .drain(..)
                .map(|segment| segment.id)
                .collect(),
            segment_count: std::mem::take(&mut self.audit.response_segment_count),
            last_user_commit: self.audit.last_user_commit.take(),
            text_id: self.audit.pending_text_id.take(),
            continuation: self.audit.continuation.take(),
            response_id: None,
            first_output: false,
            cancel_requested: None,
        });
        self.audit.response_counts.clear();
        self.record(
            "response_request",
            "sent",
            self.response_links(None),
            Value::Null,
            None,
            AuditMetrics::default(),
        );
    }

    pub(super) fn response_cancel_sent(&mut self) {
        if let Some(request) = self.audit.request.as_mut() {
            request.cancel_requested.get_or_insert_with(Instant::now);
        }
        self.record(
            "response",
            "cancel_sent",
            self.response_links(None),
            Value::Null,
            None,
            AuditMetrics::default(),
        );
    }

    pub(super) fn response_links(&self, event: Option<&Value>) -> Value {
        let event_id = event.and_then(|event| {
            identifier(
                event["response_id"]
                    .as_str()
                    .or(event["response"]["id"].as_str()),
            )
        });
        let mut links = Map::new();
        if let Some(request) = &self.audit.request
            && event_id.is_none_or(|id| {
                request
                    .response_id
                    .as_deref()
                    .is_none_or(|bound| bound == id)
            })
        {
            links.insert("request_id".into(), json!(request.id));
            links.insert("segment_ids".into(), json!(request.segment_ids));
            links.insert("segment_count".into(), json!(request.segment_count));
            if let Some(id) = &request.text_id {
                links.insert("text_id".into(), json!(id));
            }
            if let Some(continuation) = &request.continuation {
                links.insert("continuation_of".into(), continuation.clone());
            }
            if let Some(id) = &request.response_id {
                links.insert("response_id".into(), json!(id));
            }
        }
        if let Some(id) = event_id {
            links.insert("response_id".into(), json!(id));
        }
        if let Some(id) = event.and_then(|event| identifier(event["call_id"].as_str())) {
            links.insert("tool_call_id".into(), json!(id));
        }
        Value::Object(links)
    }

    pub(super) fn publish_event(&mut self, event: &Value) {
        let kind = identifier(event["type"].as_str()).unwrap_or("unknown");
        for counts in [
            &mut self.audit.event_counts,
            &mut self.audit.response_counts,
        ] {
            let bucket = if counts.len() < 128 || counts.contains_key(kind) {
                kind
            } else {
                "other"
            };
            *counts.entry(bucket.into()).or_default() += 1;
        }
        if kind == "error"
            && let Some(id) = identifier(event["error"]["event_id"].as_str())
            && let Some(index) = self
                .audit
                .awaiting_ack
                .iter()
                .position(|s| s.commit_event_id == id)
            && let Some(segment) = self.audit.awaiting_ack.remove(index)
        {
            self.audit.response_segments.retain(|s| s.id != segment.id);
            self.record(
                "audio_buffer",
                "rejected",
                json!({"segment_id":segment.id,"commit_event_id":id}),
                json!({"error_code":identifier(event["error"]["code"].as_str())}),
                None,
                AuditMetrics::default(),
            );
        }
        let item_id = identifier(event["item_id"].as_str());
        if kind == "input_audio_buffer.committed"
            && let Some(id) = item_id
            && !self.audit.item_segments.contains_key(id)
            && let Some(segment) = self.audit.awaiting_ack.pop_front()
        {
            if self.audit.item_segments.len() >= CORRELATION_LIMIT {
                self.audit.item_segments.clear();
            }
            let segment_id = segment.id;
            self.audit.item_segments.insert(id.into(), segment);
            self.record(
                "audio_buffer",
                "acknowledged",
                json!({"segment_id":segment_id,"item_id":id}),
                Value::Null,
                None,
                AuditMetrics::default(),
            );
        }
        if let Some(status) = kind.strip_prefix("conversation.item.input_audio_transcription.")
            && matches!(status, "delta" | "completed" | "failed")
        {
            let segment = item_id.and_then(|id| self.audit.item_segments.get_mut(id));
            let first = segment
                .as_ref()
                .is_some_and(|segment| !segment.first_transcript)
                && status != "failed";
            let links = json!({"item_id":item_id,"segment_id":segment.as_ref().map(|s| s.id)});
            let latency = segment.map(|s| {
                s.first_transcript |= first;
                ms(s.committed)
            });
            if first || status != "delta" || self.audit.verbose {
                self.record(
                    "transcription",
                    if status == "delta" && first {
                        "first"
                    } else {
                        status
                    },
                    links,
                    json!({"first":first,"commit_to_event_ms":latency}),
                    None,
                    AuditMetrics::default(),
                );
            }
            if status != "delta"
                && let Some(id) = item_id
            {
                self.audit.item_segments.remove(id);
            }
            return;
        }
        if kind == "response.created"
            && let Some(request) = self.audit.request.as_mut()
        {
            request.response_id = identifier(event["response"]["id"].as_str()).map(str::to_owned);
        }
        if matches!(
            kind,
            "response.text.delta"
                | "response.output_text.delta"
                | "response.function_call_arguments.done"
        ) && let Some(request) = self.audit.request.as_mut()
            && !request.first_output
        {
            request.first_output = true;
            let latency = ms(request.started);
            self.record(
                "first_response",
                "received",
                self.response_links(Some(event)),
                json!({"request_to_first_output_ms":latency,"event_type":kind}),
                None,
                AuditMetrics {
                    latency_ms: latency,
                    ..Default::default()
                },
            );
        }
        if kind == "response.function_call_arguments.done" {
            let links = self.response_links(Some(event));
            let target_hwnd = event["arguments"]
                .as_str()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .and_then(|args| args["window"]["hwnd"].as_u64().or(args["hwnd"].as_u64()));
            self.record("tool_call", "queued", links,
                json!({"tool":identifier(event["name"].as_str()), "target_hwnd":target_hwnd, "commit_to_tool_call_ms":self.audit.request.as_ref().and_then(|r| r.last_user_commit).map(ms),
                       "text_to_tool_call_ms":self.audit.request.as_ref().filter(|r| r.text_id.is_some()).and_then(|r| r.last_user_commit).map(ms),
                       "request_to_tool_call_ms":self.audit.request.as_ref().map(|r| ms(r.started))}),
                None, AuditMetrics::default());
        } else if kind == "response.done" {
            let counts = std::mem::take(&mut self.audit.response_counts);
            self.record("response", "done", self.response_links(Some(event)), json!({
                "provider_status":identifier(event["response"]["status"].as_str()),"event_counts":counts,
                "request_to_done_ms":self.audit.request.as_ref().map(|r| ms(r.started)),
                "cancel_to_done_ms":self.audit.request.as_ref().and_then(|r| r.cancel_requested).map(ms)
            }), None, AuditMetrics::default());
            if let Some(usage) = event["response"]
                .get("usage")
                .filter(|usage| usage.is_object())
            {
                self.publish_usage(usage, self.response_links(Some(event)));
            }
        } else if self.audit.verbose
            || matches!(
                kind,
                "error" | "response.created" | "session.created" | "session.updated"
            )
        {
            self.record(
                "model_event",
                "received",
                self.response_links(Some(event)),
                json!({"event_type":kind,"error_code":identifier(event["error"]["code"].as_str())}),
                None,
                AuditMetrics::default(),
            );
        }
    }

    fn publish_usage(&mut self, usage: &Value, links: Value) {
        let input = usage["input_tokens"].as_u64().unwrap_or(0);
        let output = usage["output_tokens"].as_u64().unwrap_or(0);
        let total = usage["total_tokens"]
            .as_u64()
            .unwrap_or(input.saturating_add(output));
        self.state.input_tokens = self.state.input_tokens.saturating_add(input);
        self.state.output_tokens = self.state.output_tokens.saturating_add(output);
        self.state.total_tokens = self.state.total_tokens.saturating_add(total);
        self.heartbeat();
        let mut details = Map::new();
        for key in ["input_tokens_details", "output_tokens_details"] {
            if let Some(value) = usage[key].as_object() {
                let counts: Map<String, Value> = value
                    .iter()
                    .filter(|(name, value)| {
                        name.ends_with("_tokens")
                            && identifier(Some(name)).is_some()
                            && value.is_u64()
                    })
                    .map(|(name, count)| (name.clone(), count.clone()))
                    .collect();
                if !counts.is_empty() {
                    details.insert(key.into(), Value::Object(counts));
                }
            }
        }
        self.record(
            "response_usage",
            "ok",
            links,
            Value::Object(details),
            None,
            AuditMetrics {
                input_tokens: input,
                output_tokens: output,
                total_tokens: total,
                latency_ms: self
                    .audit
                    .request
                    .as_ref()
                    .map_or(0, |request| ms(request.started)),
            },
        );
    }

    pub(super) fn continue_after(&mut self, links: &Value) {
        self.audit.continuation =
            Some(json!({"request_id":links["request_id"], "tool_call_id":links["tool_call_id"]}));
    }

    pub fn finish(&mut self, status: &str, detail: &str) {
        self.record(
            "session",
            status,
            Value::Null,
            json!({
                "event_counts":self.audit.event_counts,
                "audit_write_failures":self.state.audit_write_failures,
                "unacknowledged_segments":self.audit.awaiting_ack.len()
            }),
            Some(detail),
            AuditMetrics::default(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_failure_reaches_display_and_recovers() {
        let root = std::env::temp_dir().join(crate::event_id("audit-failure"));
        let mut display = RealtimeDisplayPublisher::new("fixture");
        display.paths = actl_core::state::SignalPaths::at(&root);
        let path = display.paths.realtime_audit_file();
        std::fs::create_dir_all(&path).unwrap();
        display.mark_request();
        display.mark_request();
        display.heartbeat();
        assert_eq!(
            display.paths.read_realtime().unwrap().audit_write_failures,
            2
        );
        std::fs::remove_dir(&path).unwrap();
        display.audit.retry_after = None;
        display.finish("completed", "fixture");
        let line = std::fs::read_to_string(&path).unwrap();
        let record: RealtimeAuditRecord = serde_json::from_str(&line).unwrap();
        assert_eq!(record.seq, 3);
        assert_eq!(record.data["audit_write_failures"], 2);
        drop(display);
        std::fs::remove_dir_all(root).unwrap();
    }
}
