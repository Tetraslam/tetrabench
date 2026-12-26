//! Removes known credential values from anything that leaves the agent phase.

use std::borrow::Cow;
use std::sync::Arc;

use serde_json::Value;
use tb_core::RewardRecord;

const MARK: &str = "[REDACTED]";
/// Shorter values would match ordinary text everywhere.
const MIN_VALUE: usize = 6;
/// Parts of a structured secret must look like a token, not like a field value.
const MIN_PART: usize = 16;

#[derive(Clone, Default)]
pub(crate) struct Redactor(Arc<[String]>);

impl Redactor {
    /// A prompt or custom command can mention a provider key even when this
    /// particular trial uses a different provider. Never resolve a login for a read.
    pub fn with_providers<'a>(values: impl IntoIterator<Item = &'a str>) -> Self {
        use tb_harnesses::Provider;
        let keys = [
            Provider::OpenRouter,
            Provider::Anthropic,
            Provider::OpenAi,
            Provider::LiteLlm,
        ]
        .into_iter()
        .filter_map(Provider::key_env)
        .filter_map(|key| std::env::var(key).ok())
        .collect::<Vec<_>>();
        let mut all = values.into_iter().collect::<Vec<_>>();
        all.extend(keys.iter().map(String::as_str));
        Self::new(all)
    }

    pub fn new<'a>(values: impl IntoIterator<Item = &'a str>) -> Self {
        let mut patterns = Vec::new();
        for value in values {
            let value = value.trim();
            add(&mut patterns, value, MIN_VALUE);
            // Output is handled line by line, and an agent may print one field of a login.
            if value.contains('\n') {
                for line in value.lines() {
                    add(&mut patterns, line.trim(), MIN_PART);
                }
            }
            if let Ok(json) = serde_json::from_str::<Value>(value) {
                leaves(&json, &mut patterns);
            }
        }
        // Longest first, so that a value containing another is replaced whole.
        patterns.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        patterns.dedup();
        Self(patterns.into())
    }

    pub fn text<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let mut text = Cow::Borrowed(text);
        for pattern in self.0.iter() {
            if text.contains(pattern.as_str()) {
                text = Cow::Owned(text.replace(pattern.as_str(), MARK));
            }
        }
        text
    }

    /// Binary content with a credential in it is dropped rather than patched.
    pub fn bytes(&self, bytes: Vec<u8>) -> Option<Vec<u8>> {
        match String::from_utf8(bytes) {
            Ok(text) => Some(match self.text(&text) {
                Cow::Borrowed(_) => text.into_bytes(),
                Cow::Owned(clean) => clean.into_bytes(),
            }),
            Err(error) => {
                let bytes = error.into_bytes();
                let dirty = matches!(
                    self.text(&String::from_utf8_lossy(&bytes)),
                    Cow::Owned(clean) if clean.contains(MARK)
                        && !String::from_utf8_lossy(&bytes).contains(MARK)
                );
                (!dirty).then_some(bytes)
            }
        }
    }

    pub fn reward(&self, mut reward: RewardRecord) -> RewardRecord {
        let clean = |text: String| self.text(&text).into_owned();
        reward.notes = reward.notes.map(clean);
        reward.gates = reward
            .gates
            .into_iter()
            .map(|(name, mut gate)| {
                gate.message = gate.message.map(clean);
                gate.unit = gate.unit.map(clean);
                (clean(name), gate)
            })
            .collect();
        reward.metrics = reward
            .metrics
            .into_iter()
            .map(|(name, value)| (clean(name), value))
            .collect();
        reward
    }
}

fn add(patterns: &mut Vec<String>, value: &str, min: usize) {
    if value.len() < min {
        return;
    }
    patterns.push(value.to_owned());
    // As it appears inside a harness's JSON events.
    let escaped = Value::from(value).to_string();
    let escaped = &escaped[1..escaped.len() - 1];
    if escaped != value {
        patterns.push(escaped.to_owned());
    }
}

fn leaves(value: &Value, patterns: &mut Vec<String>) {
    match value {
        Value::String(text) => add(patterns, text, MIN_PART),
        Value::Array(items) => items.iter().for_each(|item| leaves(item, patterns)),
        Value::Object(fields) => fields.values().for_each(|item| leaves(item, patterns)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_and_their_parts_are_removed() {
        let login = r#"{"tokens":{"refresh":"refresh-0123456789abcdef"},"mode":"chat"}"#;
        let redactor = Redactor::new(["sk-secret", "sk-secret-longer", login, "a\"quoted\\one"]);
        assert_eq!(
            redactor.text("sk-secret-longer sk-secret"),
            "[REDACTED] [REDACTED]"
        );
        assert_eq!(
            redactor.text("got refresh-0123456789abcdef in chat"),
            "got [REDACTED] in chat"
        );
        let event = serde_json::json!({"text": "a\"quoted\\one"}).to_string();
        assert_eq!(redactor.text(&event), r#"{"text":"[REDACTED]"}"#);
        assert!(matches!(redactor.text("clean"), Cow::Borrowed(_)));
        // Too short to tell apart from ordinary text.
        assert_eq!(Redactor::new(["", "a"]).text("banana"), "banana");
    }

    #[test]
    fn binary_files_with_a_credential_are_dropped() {
        let redactor = Redactor::new(["sk-secret"]);
        assert_eq!(redactor.bytes(b"\xff\x00".to_vec()).unwrap(), b"\xff\x00");
        assert!(redactor.bytes(b"\xffsk-secret".to_vec()).is_none());
        assert_eq!(
            redactor.bytes(b"sk-secret".to_vec()).unwrap(),
            b"[REDACTED]"
        );
    }
}
