use crate::digest::{self, clip};

const HEADING: &str = "\n\nFailure report";
const LABELS: [&str; 3] = ["Tried", "Failed", "Next steps"];
const FIELD_LIMIT: usize = 600;

pub const FORMAT: &str = "three lines: `Tried:` what you attempted, `Failed:` what did not work, with the exact error, and `Next steps:` what you recommend doing";

pub enum Asked {
    No,
    Reply(String),
    Quota,
    Silent,
}

pub fn complete(reason: &str, answer: &str) -> bool {
    written([reason, answer]).iter().all(Option::is_some)
}

fn written<'a>(sources: impl IntoIterator<Item = &'a str>) -> [Option<String>; 3] {
    let mut written: [Option<String>; 3] = Default::default();
    for source in sources {
        for (field, found) in written.iter_mut().zip(sections(source)) {
            if field.is_none() {
                *field = found;
            }
        }
    }
    written
}

pub fn attach(model: &str, status: &str, reason: &str, stdout: &str) -> String {
    attach_asked(model, status, reason, stdout, &Asked::No)
}

pub fn attach_asked(
    model: &str,
    status: &str,
    reason: &str,
    stdout: &str,
    asked: &Asked,
) -> String {
    let seen = digest::read(stdout);
    let reply = match asked {
        Asked::Reply(reply) => reply.as_str(),
        _ => "",
    };
    let written = written([reason, reply, seen.answer.as_deref().unwrap_or_default()]);
    let gap = match asked {
        Asked::Quota => "the worker's quota ran out",
        Asked::Reply(_) | Asked::Silent => "the worker was asked and did not give it",
        Asked::No => "the worker could not be asked",
    };
    let author = match written.iter().flatten().count() {
        3 => "written by the worker".to_string(),
        0 => format!("written by Santaro, {gap}"),
        _ => format!("partly written by Santaro, {gap}"),
    };
    let headline = headline(reason);
    let [tried, failed, next] = written;
    let tried = tried.unwrap_or_else(|| {
        seen.activity
            .map(|activity| format!("Last activity: {activity}"))
            .or(seen.answer.filter(|answer| !answer.trim().is_empty()))
            .unwrap_or_else(|| "Nothing recorded: no answer or tool activity.".into())
    });
    let failed = failed.unwrap_or_else(|| {
        if seen.errors.is_empty() {
            headline.clone()
        } else {
            format!("{headline} Recent errors: {}", seen.errors.join(" | "))
        }
    });
    let next = next.unwrap_or_else(|| advice(status).into());
    let body = LABELS
        .iter()
        .zip([tried, failed, next])
        .map(|(label, text)| format!("{label}: {}", clip(text.trim(), FIELD_LIMIT)))
        .collect::<Vec<_>>()
        .join("\n");
    format!("{headline}{HEADING} ({model}, {author}):\n{body}")
}

fn advice(status: &str) -> &'static str {
    match status {
        "incomplete" => {
            "Check the working directory for partial changes, then re-route only the unfinished part, split smaller if it hit a limit."
        }
        "timed_out" => {
            "Check the working directory for partial changes, then split the task smaller before retrying."
        }
        _ => {
            "Check the working directory for partial changes, fix the error, then retry or pick another backend with preferred_model."
        }
    }
}

pub fn headline(reason: &str) -> String {
    let text = reason.split(HEADING).next().unwrap_or_default();
    let before = text
        .lines()
        .take_while(|line| label(line).is_none())
        .collect::<Vec<_>>()
        .join("\n");
    if !before.trim().is_empty() {
        return before.trim().to_string();
    }
    let [_, failed, _] = sections(text);
    clip(failed.as_deref().unwrap_or(text).trim(), FIELD_LIMIT)
}

pub fn blocks(reason: &str) -> &str {
    reason.find(HEADING).map_or("", |start| &reason[start..])
}

pub fn collect<'a>(reason: &str, attempts: impl Iterator<Item = &'a str>) -> String {
    let reports: String = attempts.map(blocks).collect();
    let own = reason.split(HEADING).next().unwrap_or_default();
    if reports.is_empty() {
        reason.to_string()
    } else {
        format!("{}{reports}", headline(own))
    }
}

pub fn shorten(reason: &str, limit: usize) -> String {
    let blocks = blocks(reason);
    let start = &reason[..reason.len() - blocks.len()];
    format!("{}{blocks}", clip(start, limit))
}

fn sections(text: &str) -> [Option<String>; 3] {
    let mut found: [Option<String>; 3] = Default::default();
    let mut current = None;
    for line in text.lines() {
        if line.contains("SANTARO_STATUS:") {
            current = None;
            continue;
        }
        let (index, rest) = match (label(line), current) {
            (Some((index, rest)), _) => {
                current = Some(index);
                found[index] = None;
                (index, rest)
            }
            (None, Some(index)) => (index, line.trim()),
            (None, None) => continue,
        };
        if !rest.is_empty() {
            let field = found[index].get_or_insert_default();
            if !field.is_empty() {
                field.push(' ');
            }
            field.push_str(rest);
        }
    }
    found
}

fn label(line: &str) -> Option<(usize, &str)> {
    let decoration = |c: char| c.is_whitespace() || matches!(c, '*' | '_' | '#' | '-');
    let line = line.trim_start_matches(decoration);
    LABELS.iter().enumerate().find_map(|(index, label)| {
        let head = line.get(..label.len())?;
        if !head.eq_ignore_ascii_case(label) {
            return None;
        }
        let rest = line[label.len()..].trim_start_matches(decoration);
        let rest = if rest.is_empty() {
            rest
        } else {
            rest.strip_prefix(':')?
        };
        Some((index, rest.trim_matches(decoration)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_the_worker_wrote() {
        let reason = "**Tried:** edited a.rs\n## Failed\ntests: E0308\nNext steps: fix the type";
        let report = attach("codex", "incomplete", reason, "");
        assert!(
            report.starts_with("tests: E0308\n\nFailure report (codex, written by the worker):")
        );
        assert!(
            report.ends_with("Tried: edited a.rs\nFailed: tests: E0308\nNext steps: fix the type")
        );
    }

    #[test]
    fn writes_one_from_the_record_when_the_worker_could_not() {
        let stdout = r#"{"type":"item.completed","item":{"type":"command_execution","command":"cargo test","exit_code":101}}"#;
        let report = attach("codex", "timed_out", "CLI exceeded the timeout", stdout);
        assert!(report.contains("written by Santaro"), "{report}");
        assert!(
            report.contains("Tried: Last activity: ran `cargo test`"),
            "{report}"
        );
        assert!(
            report.contains("Failed: CLI exceeded the timeout Recent errors:"),
            "{report}"
        );
        assert!(
            report.contains("Next steps: Check the working directory"),
            "{report}"
        );
    }

    #[test]
    fn collects_every_attempts_report_once() {
        let first = attach("codex", "incomplete", "tests could not run", "");
        let second = attach("agy", "failed", "CLI exited", "");
        let all = collect(&second, [first.as_str(), second.as_str()].into_iter());
        assert_eq!(all.matches("Failure report").count(), 2, "{all}");
        assert!(
            all.starts_with("CLI exited\n\nFailure report (codex"),
            "{all}"
        );
    }
}
