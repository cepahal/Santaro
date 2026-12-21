//! Short readings of a backend's saved output, so the orchestrator never has to
//! read raw stream-json: the final answer, what it is doing now, and any errors.

use crate::db::{AttemptStatus, TaskStatus};
use serde::Serialize;
use serde_json::Value;

/// Longest final answer handed back; the rest stays in the database.
pub const ANSWER_LIMIT: usize = 3000;
const ACTIVITY_LIMIT: usize = 240;
const ERROR_LIMIT: usize = 3;

#[derive(Debug, Serialize, Clone)]
pub struct AttemptDigest {
    pub model: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_activity: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    pub output_bytes: u64,
}

#[derive(Debug, Serialize, Clone)]
pub struct TaskDigest {
    pub task_id: String,
    pub status: String,
    pub elapsed_seconds: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The latest attempt; earlier ones only by model and status.
    pub latest: Option<AttemptDigest>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub earlier_attempts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmation: Option<Value>,
}

pub fn task(status: &TaskStatus) -> TaskDigest {
    let latest = status.attempts.last().map(attempt);
    let earlier = status
        .attempts
        .iter()
        .rev()
        .skip(1)
        .rev()
        .map(|a| format!("{}: {}", a.model, a.status))
        .collect();
    TaskDigest {
        task_id: status.task_id.clone(),
        status: status.status.clone(),
        elapsed_seconds: status.elapsed_seconds,
        reason: status.reason.as_deref().map(|r| clip(r, 600)),
        latest,
        earlier_attempts: earlier,
        confirmation: status
            .confirmation
            .as_ref()
            .and_then(|c| serde_json::to_value(c).ok()),
    }
}

pub fn attempt(attempt: &AttemptStatus) -> AttemptDigest {
    let reading = read(&attempt.stdout);
    let mut errors = reading.errors;
    for line in attempt.stderr.lines().rev() {
        if errors.len() >= ERROR_LIMIT {
            break;
        }
        if looks_like_error(line) {
            errors.push(clip(line.trim(), 300));
        }
    }
    let answer = reading.answer.or_else(|| {
        // Plain-text output (the local model, or an unknown format): its tail.
        (!attempt.stdout.trim_start().starts_with('{') && attempt.status != "running")
            .then(|| tail(attempt.stdout.trim(), ANSWER_LIMIT))
            .filter(|text| !text.is_empty())
    });
    AttemptDigest {
        model: attempt.model.clone(),
        status: attempt.status.clone(),
        reason: attempt.reason.as_deref().map(|r| clip(r, 600)),
        answer: answer.map(|a| tail_keep_start(&a, ANSWER_LIMIT)),
        last_activity: reading.activity,
        warning: reading.warning,
        errors,
        output_bytes: attempt.stdout_bytes + attempt.stderr_bytes,
    }
}

#[derive(Default)]
struct Reading {
    answer: Option<String>,
    activity: Option<String>,
    warning: Option<String>,
    errors: Vec<String>,
}

/// Reads stream-json from Claude, Codex or agy. Unknown lines are ignored.
fn read(stdout: &str) -> Reading {
    let mut reading = Reading::default();
    let mut errors = Vec::new();
    for line in stdout.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        // Claude
        match record["type"].as_str() {
            Some("result") => {
                if let Some(text) = record["result"].as_str() {
                    reading.answer = Some(text.to_string());
                }
            }
            Some("assistant") => {
                for part in record["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    match part["type"].as_str() {
                        Some("text") => {
                            if let Some(text) = part["text"].as_str() {
                                reading.activity = Some(clip(text.trim(), ACTIVITY_LIMIT));
                            }
                        }
                        Some("tool_use") => {
                            reading.activity = Some(tool_line(
                                part["name"].as_str().unwrap_or("tool"),
                                &part["input"],
                            ));
                        }
                        _ => {}
                    }
                }
            }
            Some("user") => {
                for part in record["message"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    if part["type"].as_str() == Some("tool_result")
                        && part["is_error"].as_bool() == Some(true)
                    {
                        errors.push(clip(&content_text(&part["content"]), 300));
                    }
                }
            }
            // Codex
            Some("item.completed") | Some("item.started") => {
                let item = &record["item"];
                match item["type"].as_str() {
                    Some("agent_message") if record["type"] == "item.completed" => {
                        if let Some(text) = item["text"].as_str() {
                            reading.answer = Some(text.to_string());
                        }
                    }
                    Some("command_execution") => {
                        let command = item["command"].as_str().unwrap_or("");
                        reading.activity = Some(clip(&format!("ran `{command}`"), ACTIVITY_LIMIT));
                        if item["exit_code"].as_i64().is_some_and(|code| code != 0) {
                            errors.push(clip(
                                &format!("`{command}` exited {}", item["exit_code"]),
                                300,
                            ));
                        }
                    }
                    Some("file_change") => {
                        reading.activity = Some("edited files".into());
                    }
                    Some("reasoning") => {
                        if let Some(text) = item["text"].as_str() {
                            reading.activity = Some(clip(text.trim(), ACTIVITY_LIMIT));
                        }
                    }
                    _ => {}
                }
            }
            Some("warning") => {
                reading.warning = record["text"].as_str().map(|s| clip(s, 400));
            }
            Some("tool") => {
                if let (Some(action), Some(path)) =
                    (record["action"].as_str(), record["path"].as_str())
                {
                    reading.activity = Some(clip(&format!("{action} {path}"), ACTIVITY_LIMIT));
                }
            }
            Some("error") | Some("turn.failed") => {
                errors.push(clip(&record.to_string(), 300));
            }
            _ => {}
        }
        // agy
        match record["event"].as_str() {
            Some("result") => {
                if let Some(text) = record["result"]["response"].as_str() {
                    reading.answer = Some(text.to_string());
                }
            }
            Some("step_update") => {
                let step = &record["step_update"];
                let info = &step["tool_info"];
                if let Some(name) = info["name"].as_str() {
                    reading.activity = Some(tool_line(name, &info["parameters"]));
                }
                if step["state"].as_str() == Some("ERROR") {
                    let message = info["error"]["message"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| step.to_string());
                    errors.push(clip(&message, 300));
                }
            }
            Some("error") => errors.push(clip(&record.to_string(), 300)),
            _ => {}
        }
    }
    let skip = errors.len().saturating_sub(ERROR_LIMIT);
    reading.errors = errors.into_iter().skip(skip).collect();
    reading
}

fn tool_line(name: &str, input: &Value) -> String {
    let target = [
        "file_path",
        "path",
        "command",
        "CommandLine",
        "pattern",
        "TargetFile",
    ]
    .iter()
    .find_map(|key| input[*key].as_str());
    clip(
        &match target {
            Some(target) => format!("{name} {target}"),
            None => name.to_string(),
        },
        ACTIVITY_LIMIT,
    )
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join(" "),
        other => other.to_string(),
    }
}

fn looks_like_error(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    (lower.contains("error") || lower.contains("panicked") || lower.contains("fatal"))
        && !lower.contains("0 error")
}

/// At most `limit` bytes, cut on a character boundary, with a marker.
pub fn clip(text: &str, limit: usize) -> String {
    let text = text.replace('\n', " ");
    if text.len() <= limit {
        return text;
    }
    format!("{}…", &text[..text.floor_char_boundary(limit)])
}

fn tail(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    format!("…{}", &text[text.ceil_char_boundary(text.len() - limit)..])
}

/// Keeps the start and the end of a long answer: the summary and the status marker.
fn tail_keep_start(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_string();
    }
    let head = &text[..text.floor_char_boundary(limit * 2 / 3)];
    let rest = &text[text.ceil_char_boundary(text.len() - limit / 3)..];
    format!(
        "{head}\n…[{} bytes omitted]…\n{rest}",
        text.len() - head.len() - rest.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(model: &str, stdout: &str, state: &str) -> AttemptStatus {
        AttemptStatus {
            model: model.into(),
            status: state.into(),
            exit_code: None,
            reason: None,
            stdout: stdout.into(),
            stderr: String::new(),
            stdout_bytes: stdout.len() as u64,
            stderr_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
        }
    }

    #[test]
    fn reads_claude_answers_tools_and_errors() {
        let out = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Edit","input":{"file_path":"src/App.tsx"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","is_error":true,"content":"String not found"}]}}
{"type":"result","result":"Done.\nSANTARO_STATUS: COMPLETE"}
"#;
        let digest = attempt(&status("claude", out, "completed"));
        assert_eq!(
            digest.answer.as_deref(),
            Some("Done.\nSANTARO_STATUS: COMPLETE")
        );
        assert_eq!(digest.last_activity.as_deref(), Some("Edit src/App.tsx"));
        assert_eq!(digest.errors, vec!["String not found".to_string()]);
    }

    #[test]
    fn reads_agy_and_codex() {
        let agy = r#"{"event":"step_update","step_update":{"state":"ERROR","tool_info":{"name":"run","error":{"message":"boom"}}}}
{"event":"result","result":{"response":"ok"}}"#;
        let digest = attempt(&status("agy", agy, "completed"));
        assert_eq!(digest.answer.as_deref(), Some("ok"));
        assert_eq!(digest.errors, vec!["boom".to_string()]);
        let codex = r#"{"type":"item.completed","item":{"type":"command_execution","command":"pnpm test","exit_code":1}}
{"type":"item.completed","item":{"type":"agent_message","text":"fixed"}}"#;
        let digest = attempt(&status("codex", codex, "completed"));
        assert_eq!(digest.answer.as_deref(), Some("fixed"));
        assert_eq!(digest.errors.len(), 1);
    }

    #[test]
    fn keeps_long_answers_short() {
        let long = format!(
            "{{\"type\":\"result\",\"result\":{}}}",
            serde_json::to_string(&"x".repeat(20_000)).unwrap()
        );
        let digest = attempt(&status("claude", &long, "completed"));
        assert!(digest.answer.unwrap().len() < ANSWER_LIMIT + 64);
    }
}
