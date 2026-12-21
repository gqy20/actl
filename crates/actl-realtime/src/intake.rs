use serde_json::Value;

/// PCM is forwarded continuously. Bound manual commits so a long utterance
/// can reach the model while the next portion is still being captured.
#[derive(Default)]
pub(super) struct Segment {
    chunks: u16,
    quiet: u8,
}

impl Segment {
    pub(super) fn push(&mut self, voiced: bool) -> Option<&'static str> {
        if voiced {
            self.quiet = 0;
        } else if self.chunks == 0 {
            return None;
        } else {
            self.quiet += 1;
        }
        self.chunks += 1;
        let reason = if self.quiet >= 25 {
            "silence"
        } else if self.chunks >= 125 {
            "max_duration"
        } else {
            return None;
        };
        *self = Self::default();
        Some(reason)
    }

    pub(super) fn active(&self) -> bool {
        self.chunks > 0
    }
}

pub(super) fn preview(event: &Value) -> String {
    event["text"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .chain(event["stash"].as_str().unwrap_or_default().chars())
        .take(400)
        .collect()
}

pub(super) fn stop_requested(transcript: &str) -> bool {
    transcript
        .split(['，', '。', '！', '？', ',', '.', '!', '?', '；', ';', '\n'])
        .map(str::trim)
        .any(|clause| {
            matches!(clause, "停" | "停一下" | "暂停" | "停止" | "停止操作")
                || clause.starts_with("先别")
                || matches!(
                    clause.to_ascii_lowercase().as_str(),
                    "stop" | "pause" | "stop for now"
                )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commits_continuous_speech_and_short_clauses() {
        let mut segment = Segment::default();
        assert!((0..124).all(|_| segment.push(true).is_none()));
        assert_eq!(segment.push(true), Some("max_duration"));
        assert!((0..50).all(|_| segment.push(false).is_none()));
        assert!(segment.push(true).is_none());
        assert!((0..24).all(|_| segment.push(false).is_none()));
        assert_eq!(segment.push(false), Some("silence"));
    }

    #[test]
    fn corrections_and_normal_speech_are_distinct() {
        assert!(stop_requested("停，先别移。"));
        assert!(!stop_requested("顺便往右移，不要停"));
        assert!(!stop_requested("把视频停在六秒"));
        assert_eq!(
            preview(&serde_json::json!({"text":"打开", "stash":"记事本"})),
            "打开记事本"
        );
    }
}
