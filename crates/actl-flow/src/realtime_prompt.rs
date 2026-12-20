//! Versioned YAML prompt contract for the local realtime agent session.

use actl_core::CtlError;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RealtimePrompt {
    pub schema_version: u32,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub model: String,
    #[serde(default)]
    pub system: String,
    #[serde(default)]
    pub user_instruction: String,
    #[serde(default)]
    pub rules: Vec<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub safety: PromptSafety,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PromptSafety {
    #[serde(default = "default_true")]
    pub require_verify_after_write: bool,
    #[serde(default = "default_true")]
    pub user_interrupt_priority: bool,
    #[serde(default = "default_one")]
    pub max_pending_writes: u32,
}

impl Default for PromptSafety {
    fn default() -> Self {
        Self {
            require_verify_after_write: true,
            user_interrupt_priority: true,
            max_pending_writes: 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedPrompt {
    pub system: String,
    pub user_instruction: String,
    pub content_digest: String,
}

fn default_true() -> bool {
    true
}

fn default_one() -> u32 {
    1
}

pub fn parse(text: &str) -> Result<RealtimePrompt, CtlError> {
    let value = super::decode_yaml(text)?;
    let prompt: RealtimePrompt = serde_json::from_value(value)
        .map_err(|error| CtlError::protocol(format!("invalid realtime prompt: {error}")))?;
    if prompt.schema_version != 1 {
        return Err(CtlError::protocol(
            "realtime prompt requires schema_version 1",
        ));
    }
    if prompt.name.trim().is_empty() || prompt.model.trim().is_empty() {
        return Err(CtlError::protocol(
            "realtime prompt name and model must not be empty",
        ));
    }
    if prompt.max_pending_writes_is_zero() {
        return Err(CtlError::protocol(
            "realtime prompt max_pending_writes must be positive",
        ));
    }
    Ok(prompt)
}

impl RealtimePrompt {
    fn max_pending_writes_is_zero(&self) -> bool {
        self.safety.max_pending_writes == 0
    }

    pub fn render(&self) -> Result<RenderedPrompt, CtlError> {
        let mut system = self.system.trim().to_owned();
        if !self.rules.is_empty() {
            let rules = self
                .rules
                .iter()
                .enumerate()
                .map(|(index, rule)| format!("{}. {}", index + 1, rule.trim()))
                .collect::<Vec<_>>()
                .join("\n");
            if !system.is_empty() {
                system.push_str("\n\n");
            }
            system.push_str("Rules:\n");
            system.push_str(&rules);
        }
        let canonical = serde_json::to_vec(self)
            .map_err(|error| CtlError::internal(format!("prompt digest encode failed: {error}")))?;
        Ok(RenderedPrompt {
            system,
            user_instruction: self.user_instruction.trim().to_owned(),
            content_digest: stable_digest(&canonical),
        })
    }
}

pub fn load(path: &Path) -> Result<RealtimePrompt, CtlError> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| CtlError::internal(format!("cannot read realtime prompt: {error}")))?;
    parse(&text)
}

fn stable_digest(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const YAML: &str = r#"
schema_version: 1
name: desktop_agent_default
description: first phase
model: qwen3.8-omni-flash-realtime
system: |
  You operate Windows through local actl tools.
user_instruction: |
  Follow the latest user intent.
rules:
  - User interruption has priority.
  - Verify every write.
tools:
  - snapshot
  - click
safety:
  require_verify_after_write: true
  user_interrupt_priority: true
  max_pending_writes: 1
"#;

    #[test]
    fn parses_and_renders_versioned_prompt() {
        let prompt = parse(YAML).expect("prompt parses");
        let rendered = prompt.render().expect("prompt renders");
        assert!(rendered.system.contains("User interruption has priority"));
        assert_eq!(rendered.user_instruction, "Follow the latest user intent.");
        assert_eq!(rendered.content_digest.len(), 16);
    }

    #[test]
    fn rejects_zero_pending_writes_and_unknown_fields() {
        let zero = YAML.replace("max_pending_writes: 1", "max_pending_writes: 0");
        assert!(parse(&zero).is_err());
        assert!(parse(&format!("{YAML}\nextra: true\n")).is_err());
    }
}
