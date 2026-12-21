use crate::config::Backend;
use serde_json::Value;

// Backends stream newline-delimited JSON. Skip oversized lines without losing
// the next record, and keep token accounting independent of the saved tail.
const MAX_LINE: usize = 2 * 1024 * 1024;

#[derive(Default)]
pub struct TokenCounter {
    line: Vec<u8>,
    skip_line: bool,
    pub total: Option<u64>,
}

impl TokenCounter {
    pub fn push(&mut self, model: Backend, chunk: &[u8]) {
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            if !self.skip_line {
                if self.line.len() + part.len() <= MAX_LINE {
                    self.line.extend_from_slice(part);
                } else {
                    self.line.clear();
                    self.skip_line = true;
                }
            }
            if part.ends_with(b"\n") {
                self.finish_line(model);
            }
        }
    }

    pub fn finish_line(&mut self, model: Backend) {
        if !self.skip_line
            && let Ok(record) = serde_json::from_slice::<Value>(&self.line)
            && let Some(tokens) = tokens(model, &record)
        {
            self.total = Some(match model {
                Backend::Codex | Backend::Ollama | Backend::Opencode => {
                    self.total.unwrap_or(0).saturating_add(tokens)
                }
                Backend::Agy | Backend::Claude => tokens,
            });
        }
        self.line.clear();
        self.skip_line = false;
    }
}

fn tokens(model: Backend, record: &Value) -> Option<u64> {
    let kind = record["type"].as_str();
    match model {
        Backend::Codex if kind == Some("turn.completed") => {
            let usage = &record["usage"];
            Some(
                usage["input_tokens"]
                    .as_u64()?
                    .saturating_add(usage["output_tokens"].as_u64()?),
            )
        }
        Backend::Claude if kind == Some("result") => {
            let usage = &record["usage"];
            Some(
                usage["input_tokens"]
                    .as_u64()?
                    .saturating_add(usage["output_tokens"].as_u64()?)
                    .saturating_add(usage["cache_creation_input_tokens"].as_u64().unwrap_or(0))
                    .saturating_add(usage["cache_read_input_tokens"].as_u64().unwrap_or(0)),
            )
        }
        Backend::Agy if record["event"] == "result" => {
            record["result"]["usage"]["total_tokens"].as_u64()
        }
        // One step_finish per model call; each counts the context it read.
        Backend::Opencode if kind == Some("step_finish") => {
            let usage = &record["part"]["tokens"];
            Some(
                usage["input"]
                    .as_u64()?
                    .saturating_add(usage["output"].as_u64().unwrap_or(0))
                    .saturating_add(usage["reasoning"].as_u64().unwrap_or(0)),
            )
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accumulates_codex_turns_without_counting_cached_input_twice() {
        let mut counter = TokenCounter::default();
        let record = br#"{"type":"turn.completed","usage":{"input_tokens":50,"cached_input_tokens":20,"output_tokens":10}}"#;
        counter.push(Backend::Codex, &record[..17]);
        counter.push(Backend::Codex, &record[17..]);
        counter.push(Backend::Codex, b"\n");
        counter.push(Backend::Codex, record);
        counter.finish_line(Backend::Codex);
        assert_eq!(counter.total, Some(120));
    }

    #[test]
    fn reads_provider_totals_and_ignores_prose() {
        assert_eq!(
            tokens(
                Backend::Claude,
                &serde_json::json!({
                    "type": "result", "usage": {
                      "input_tokens": 12, "output_tokens": 9,
                      "cache_creation_input_tokens": 1, "cache_read_input_tokens": 3
                    }
                })
            ),
            Some(25)
        );
        assert_eq!(
            tokens(
                Backend::Agy,
                &serde_json::json!({
                    "event": "result", "result": { "usage": { "total_tokens": 240 } }
                })
            ),
            Some(240)
        );
        assert_eq!(
            tokens(
                Backend::Opencode,
                &serde_json::json!({
                    "type": "step_finish",
                    "part": { "tokens": { "total": 13017, "input": 12986, "output": 31, "reasoning": 0 } }
                })
            ),
            Some(13017)
        );
        assert_eq!(
            tokens(Backend::Claude, &serde_json::json!({"type":"assistant"})),
            None
        );
    }
}
