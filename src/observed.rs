//! Real quota readings reported by the backends themselves.
//!
//! Local estimates drift: their capacities are guesses. Claude Code streams a
//! `rate_limit_event` with its five-hour and seven-day utilization, and Codex
//! writes `rate_limits` into its rollout files. When a reading exists, the
//! usage report starts from it and adds only the estimates recorded since.

use serde::Serialize;
use serde_json::Value;
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    time::SystemTime,
};

/// One reading. Percentages are 0–100; resets are Unix seconds.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Observed {
    pub five_pct: Option<f64>,
    pub five_reset: Option<i64>,
    pub weekly_pct: Option<f64>,
    pub weekly_reset: Option<i64>,
}

impl Observed {
    pub fn is_empty(&self) -> bool {
        self.five_pct.is_none() && self.weekly_pct.is_none()
    }
}

fn window(value: &Value) -> Option<(f64, Option<i64>)> {
    let utilization = value["utilization"].as_f64()?;
    // Claude reports a 0–1 fraction.
    let pct = if utilization <= 1.0 {
        utilization * 100.0
    } else {
        utilization
    };
    Some((pct.clamp(0.0, 100.0), value["resetsAt"].as_i64()))
}

/// A Claude Code `rate_limit_event` → reading.
pub fn claude(record: &Value) -> Option<Observed> {
    if record["type"].as_str() != Some("rate_limit_event") {
        return None;
    }
    let info = &record["rate_limit_info"];
    let mut observed = Observed::default();
    let windows = &info["unifiedWindows"];
    if let Some((pct, reset)) = window(&windows["five_hour"]) {
        observed.five_pct = Some(pct);
        observed.five_reset = reset;
    }
    if let Some((pct, reset)) = window(&windows["seven_day"]) {
        observed.weekly_pct = Some(pct);
        observed.weekly_reset = reset;
    }
    if observed.is_empty()
        && let Some((pct, reset)) = window(info)
    {
        match info["rateLimitType"].as_str() {
            Some("five_hour") => {
                observed.five_pct = Some(pct);
                observed.five_reset = reset.or_else(|| info["resetsAt"].as_i64());
            }
            Some("seven_day") => {
                observed.weekly_pct = Some(pct);
                observed.weekly_reset = reset.or_else(|| info["resetsAt"].as_i64());
            }
            _ => {}
        }
    }
    // A rejected request means the window is full, whatever the last fraction said.
    if info["status"].as_str() == Some("rejected") && info["isUsingOverage"].as_bool() != Some(true)
    {
        match info["rateLimitType"].as_str() {
            Some("seven_day") => observed.weekly_pct = Some(100.0),
            _ => observed.five_pct = Some(100.0),
        }
        observed.five_reset = observed.five_reset.or_else(|| info["resetsAt"].as_i64());
    }
    (!observed.is_empty()).then_some(observed)
}

/// A Codex `rate_limits` object (from a rollout `token_count` event) → reading.
pub fn codex_limits(limits: &Value) -> Option<Observed> {
    let mut observed = Observed::default();
    for key in ["primary", "secondary"] {
        let limit = &limits[key];
        let Some(pct) = limit["used_percent"].as_f64() else {
            continue;
        };
        let pct = pct.clamp(0.0, 100.0);
        let reset = limit["resets_at"].as_i64();
        // Codex labels windows by length: 300 minutes and 10080 minutes.
        if limit["window_minutes"].as_i64().unwrap_or(0) >= 24 * 60 {
            observed.weekly_pct = Some(pct);
            observed.weekly_reset = reset;
        } else {
            observed.five_pct = Some(pct);
            observed.five_reset = reset;
        }
    }
    (!observed.is_empty()).then_some(observed)
}

const TAIL: u64 = 512 * 1024;

fn read_tail(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let length = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(TAIL)))
        .ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The last rate-limit reading in one rollout file, with the time it was written.
pub fn codex_rollout(path: &Path) -> Option<(i64, Observed)> {
    let text = read_tail(path)?;
    let modified = fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|age| age.as_secs() as i64)?;
    text.lines().rev().find_map(|line| {
        if !line.contains("\"rate_limits\"") {
            return None;
        }
        let record: Value = serde_json::from_str(line).ok()?;
        let observed = codex_limits(&record["payload"]["rate_limits"])?;
        Some((modified, observed))
    })
}

fn newest_dirs(path: &Path, count: usize) -> Vec<PathBuf> {
    let mut entries = fs::read_dir(path)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();
    entries.sort();
    entries.into_iter().rev().take(count).collect()
}

/// Rollout files of the most recent days, newest first.
fn recent_rollouts(sessions: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for year in newest_dirs(sessions, 2) {
        for month in newest_dirs(&year, 2) {
            for day in newest_dirs(&month, 3) {
                files.extend(
                    fs::read_dir(&day)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|entry| entry.path())
                        .filter(|path| {
                            path.file_name()
                                .and_then(|name| name.to_str())
                                .is_some_and(|name| {
                                    name.starts_with("rollout-") && name.ends_with(".jsonl")
                                })
                        }),
                );
            }
        }
    }
    files.sort_by_key(|path| {
        std::cmp::Reverse(
            fs::metadata(path)
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH),
        )
    });
    files
}

/// The newest Codex reading on this machine, from any Codex session.
pub fn codex_latest(sessions: &Path) -> Option<(i64, Observed)> {
    recent_rollouts(sessions)
        .iter()
        .take(6)
        .find_map(|path| codex_rollout(path))
}

/// The reading in the rollout of one Codex thread (`codex exec --json` reports its id).
pub fn codex_latest_for(sessions: &Path, thread: &str) -> Option<(i64, Observed)> {
    recent_rollouts(sessions)
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(thread))
        })
        .find_map(|path| codex_rollout(path))
        .or_else(|| codex_latest(sessions))
}

pub fn codex_sessions_dir() -> Option<PathBuf> {
    if let Some(home) = std::env::var_os("CODEX_HOME") {
        return Some(PathBuf::from(home).join("sessions"));
    }
    let home = if cfg!(windows) {
        std::env::var_os("USERPROFILE")
    } else {
        std::env::var_os("HOME")
    }?;
    Some(PathBuf::from(home).join(".codex").join("sessions"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_claude_unified_windows() {
        let record = json!({"type": "rate_limit_event", "rate_limit_info": {
            "status": "allowed", "rateLimitType": "five_hour", "resetsAt": 100,
            "unifiedWindows": {
                "five_hour": {"utilization": 0.04, "resetsAt": 100},
                "seven_day": {"utilization": 0.48, "resetsAt": 900}
            }
        }});
        let observed = claude(&record).unwrap();
        assert!((observed.five_pct.unwrap() - 4.0).abs() < 1e-9);
        assert_eq!(observed.five_reset, Some(100));
        assert!((observed.weekly_pct.unwrap() - 48.0).abs() < 1e-9);
        assert_eq!(observed.weekly_reset, Some(900));
    }

    #[test]
    fn rejected_claude_event_fills_the_window() {
        let record = json!({"type": "rate_limit_event", "rate_limit_info": {
            "status": "rejected", "rateLimitType": "five_hour", "resetsAt": 100
        }});
        assert_eq!(claude(&record).unwrap().five_pct, Some(100.0));
        assert_eq!(claude(&json!({"type": "assistant"})), None);
    }

    #[test]
    fn reads_codex_windows_by_length() {
        let limits = json!({
            "primary": {"used_percent": 97.0, "window_minutes": 300, "resets_at": 10},
            "secondary": {"used_percent": 51.0, "window_minutes": 10080, "resets_at": 20}
        });
        let observed = codex_limits(&limits).unwrap();
        assert_eq!(observed.five_pct, Some(97.0));
        assert_eq!(observed.weekly_pct, Some(51.0));
        assert_eq!(observed.weekly_reset, Some(20));
        assert_eq!(
            codex_limits(&json!({"primary": null, "secondary": null})),
            None
        );
    }

    #[test]
    fn reads_the_last_reading_of_a_rollout() {
        let dir = tempfile::tempdir().unwrap();
        let day = dir.path().join("2026/12/13");
        fs::create_dir_all(&day).unwrap();
        let line = |pct: f64| {
            json!({"type": "event_msg", "payload": {"type": "token_count", "rate_limits": {
                "primary": {"used_percent": pct, "window_minutes": 300, "resets_at": 5}
            }}})
            .to_string()
        };
        fs::write(
            day.join("rollout-2026-12-13T01-00-00-abc.jsonl"),
            format!("{}\n{{\"type\":\"other\"}}\n{}\n", line(10.0), line(42.0)),
        )
        .unwrap();
        let (_, observed) = codex_latest(dir.path()).unwrap();
        assert_eq!(observed.five_pct, Some(42.0));
    }
}
