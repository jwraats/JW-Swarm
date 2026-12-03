//! Parsing of OpenAI chat-completion payloads into generation settings, and
//! the stop-sequence filter used while streaming. Pure functions, no llama.cpp.

use serde_json::Value;

/// One chat message, with content flattened to text.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

/// Generation settings taken from an OpenAI request.
#[derive(Debug, Clone, PartialEq)]
pub struct GenerationRequest {
    pub messages: Vec<ChatMessage>,
    /// Raw prompt for legacy completion-style payloads (`prompt` field).
    pub raw_prompt: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: f32,
    pub top_p: f32,
    pub seed: Option<u32>,
    pub stop: Vec<String>,
}

/// OpenAI's default sampling temperature.
const DEFAULT_TEMPERATURE: f32 = 1.0;

impl GenerationRequest {
    pub fn from_payload(payload: &Value) -> Self {
        let messages = payload
            .get("messages")
            .and_then(Value::as_array)
            .map(|msgs| {
                msgs.iter()
                    .filter_map(|m| {
                        let role = m.get("role")?.as_str()?.to_string();
                        let content = flatten_content(m.get("content").unwrap_or(&Value::Null));
                        Some(ChatMessage { role, content })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let raw_prompt = payload
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::to_string);

        // `max_completion_tokens` replaces `max_tokens` in newer OpenAI clients.
        let max_tokens = ["max_completion_tokens", "max_tokens"]
            .iter()
            .find_map(|k| payload.get(*k).and_then(Value::as_u64))
            .map(|v| v.clamp(1, u32::MAX as u64) as u32);

        let temperature = payload
            .get("temperature")
            .and_then(Value::as_f64)
            .map(|t| t.clamp(0.0, 2.0) as f32)
            .unwrap_or(DEFAULT_TEMPERATURE);
        let top_p = payload
            .get("top_p")
            .and_then(Value::as_f64)
            .map(|p| p.clamp(0.0, 1.0) as f32)
            .filter(|p| *p > 0.0)
            .unwrap_or(1.0);
        let seed = payload
            .get("seed")
            .and_then(Value::as_u64)
            .map(|s| s as u32);

        let stop = match payload.get("stop") {
            Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.is_empty())
                .take(4)
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        };

        Self {
            messages,
            raw_prompt,
            max_tokens,
            temperature,
            top_p,
            seed,
            stop,
        }
    }

    /// Plain-text transcript for models without a usable chat template.
    pub fn fallback_prompt(&self) -> String {
        if self.messages.is_empty() {
            return self.raw_prompt.clone().unwrap_or_default();
        }
        let mut out = String::new();
        for m in &self.messages {
            out.push_str(&m.role);
            out.push_str(": ");
            out.push_str(&m.content);
            out.push('\n');
        }
        out.push_str("assistant: ");
        out
    }
}

/// OpenAI content is either a string or an array of parts; keep the text.
fn flatten_content(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| match p {
                Value::String(s) => Some(s.as_str()),
                _ => p.get("text").and_then(Value::as_str),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Streams text through while watching for stop sequences.
///
/// Text that could be the start of a stop sequence is held back until it is
/// clear either way, so a stop sequence never leaks to the client.
#[derive(Debug, Default)]
pub struct StopFilter {
    stops: Vec<String>,
    pending: String,
    stopped: bool,
}

impl StopFilter {
    pub fn new(stops: Vec<String>) -> Self {
        Self {
            stops,
            ..Default::default()
        }
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Add generated text; returns the text that is safe to emit now.
    pub fn push(&mut self, piece: &str) -> String {
        if self.stopped {
            return String::new();
        }
        self.pending.push_str(piece);
        if self.stops.is_empty() {
            return std::mem::take(&mut self.pending);
        }
        if let Some(pos) = self
            .stops
            .iter()
            .filter_map(|s| self.pending.find(s.as_str()))
            .min()
        {
            self.stopped = true;
            let out = self.pending[..pos].to_string();
            self.pending.clear();
            return out;
        }
        // Hold back the longest suffix that is a prefix of some stop sequence.
        let hold = self
            .stops
            .iter()
            .map(|s| longest_suffix_prefix(&self.pending, s))
            .max()
            .unwrap_or(0);
        let cut = self.pending.len() - hold;
        let out = self.pending[..cut].to_string();
        self.pending.drain(..cut);
        out
    }

    /// Flush held-back text at the end of generation.
    pub fn finish(&mut self) -> String {
        if self.stopped {
            String::new()
        } else {
            std::mem::take(&mut self.pending)
        }
    }
}

/// Length in bytes of the longest suffix of `text` that is a proper prefix
/// of `stop`, respecting char boundaries.
fn longest_suffix_prefix(text: &str, stop: &str) -> usize {
    let max = stop.len().saturating_sub(1).min(text.len());
    (1..=max)
        .rev()
        .find(|&n| {
            let start = text.len() - n;
            text.is_char_boundary(start) && stop.starts_with(&text[start..])
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_messages_and_defaults() {
        let r = GenerationRequest::from_payload(&json!({
            "messages": [
                { "role": "system", "content": "be brief" },
                { "role": "user", "content": [{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }] },
                { "role": "assistant", "content": null }
            ]
        }));
        assert_eq!(r.messages.len(), 3);
        assert_eq!(r.messages[1].content, "a\nb");
        assert_eq!(r.messages[2].content, "");
        assert_eq!(r.max_tokens, None);
        assert_eq!(r.temperature, 1.0);
        assert_eq!(r.top_p, 1.0);
        assert!(r.stop.is_empty());
    }

    #[test]
    fn parses_sampling_and_limits() {
        let r = GenerationRequest::from_payload(&json!({
            "messages": [],
            "max_tokens": 50,
            "max_completion_tokens": 20,
            "temperature": 9.0,
            "top_p": 0.9,
            "seed": 7,
            "stop": ["\n\n", "", "END"]
        }));
        assert_eq!(r.max_tokens, Some(20));
        assert_eq!(r.temperature, 2.0);
        assert_eq!(r.top_p, 0.9);
        assert_eq!(r.seed, Some(7));
        assert_eq!(r.stop, vec!["\n\n", "END"]);
        let r = GenerationRequest::from_payload(&json!({ "stop": "x", "max_tokens": 0 }));
        assert_eq!(r.stop, vec!["x"]);
        assert_eq!(r.max_tokens, Some(1));
    }

    #[test]
    fn fallback_prompt_is_a_transcript() {
        let r = GenerationRequest::from_payload(&json!({
            "messages": [{ "role": "user", "content": "hi" }]
        }));
        assert_eq!(r.fallback_prompt(), "user: hi\nassistant: ");
        let r = GenerationRequest::from_payload(&json!({ "prompt": "raw" }));
        assert_eq!(r.fallback_prompt(), "raw");
    }

    #[test]
    fn stop_filter_passes_through_without_stops() {
        let mut f = StopFilter::new(vec![]);
        assert_eq!(f.push("ab"), "ab");
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn stop_filter_cuts_at_stop_across_pieces() {
        let mut f = StopFilter::new(vec!["END".into()]);
        assert_eq!(f.push("hello E"), "hello ");
        assert_eq!(f.push("N"), "");
        assert_eq!(f.push("D more"), "");
        assert!(f.stopped());
        assert_eq!(f.finish(), "");
    }

    #[test]
    fn stop_filter_releases_false_alarm() {
        let mut f = StopFilter::new(vec!["END".into()]);
        assert_eq!(f.push("E"), "");
        assert_eq!(f.push("x"), "Ex");
        assert_eq!(f.push("EN"), "");
        assert_eq!(f.finish(), "EN");
    }

    #[test]
    fn stop_filter_handles_multibyte() {
        let mut f = StopFilter::new(vec!["é!".into()]);
        assert_eq!(f.push("caf"), "caf");
        assert_eq!(f.push("é"), "");
        assert_eq!(f.push("!"), "");
        assert!(f.stopped());
    }
}
