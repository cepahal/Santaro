use super::*;
use tokio::io::AsyncRead;

const LIMIT: Duration = Duration::from_secs(180);
const TRIES: usize = 2;
const RECORD: usize = 2000;

pub(super) struct Answered {
    pub reply: report::Asked,
    pub tokens: Option<u64>,
    pub bytes: u64,
}

struct Turn {
    answer: Option<String>,
    quota: bool,
    tokens: Option<u64>,
    bytes: u64,
    hung: bool,
}

fn resume_args(model: Backend, configured: &[String], session: Option<&str>) -> Vec<String> {
    let mut args = configured.to_vec();
    match model {
        Backend::Claude => {
            args.push("--disallowedTools".into());
            args.push("Bash,PowerShell,Edit,Write,NotebookEdit".into());
            if let Some(id) = session {
                args.extend(["--resume".into(), id.into()]);
            }
        }
        Backend::Codex => {
            if let Some(at) = args.iter().position(|arg| arg == "--sandbox")
                && let Some(value) = args.get_mut(at + 1)
            {
                *value = "read-only".into();
            }
            if let Some(id) = session {
                let at = args
                    .iter()
                    .position(|arg| arg == "-" || prompt_prefix(arg).is_some())
                    .unwrap_or(args.len());
                args.splice(at..at, ["resume".into(), id.into()]);
            }
        }
        Backend::Agy => {
            args.retain(|arg| arg != "--dangerously-skip-permissions");
            if let Some(id) = session {
                args.extend(["--conversation".into(), id.into()]);
            }
        }
        Backend::Opencode => {
            if let Some(id) = session {
                let at = usize::from(args.first().is_some_and(|arg| arg == "run"));
                args.splice(at..at, ["--session".into(), id.into()]);
            }
        }
        Backend::Ollama => {}
    }
    args
}

fn question(reason: &str, task: Option<&str>, activity: Option<&str>) -> String {
    let record = task
        .map(|task| {
            format!(
                "You were given this task:\n{}\n\nLast recorded activity: {}\n\n",
                crate::digest::clip(task, RECORD),
                activity.unwrap_or("none")
            )
        })
        .unwrap_or_default();
    format!(
        "{record}Santaro stopped that run before it completed: {}\n\nA failure report is required. Do not run tools, change files or continue the task. Reply with only {}.",
        crate::digest::clip(reason, RECORD),
        report::FORMAT
    )
}

impl Run<'_> {
    pub(super) async fn ask_for_report(
        &self,
        reason: &str,
        session: Option<&str>,
        activity: Option<&str>,
    ) -> Answered {
        let mut answered = Answered {
            reply: report::Asked::Silent,
            tokens: None,
            bytes: 0,
        };
        let task = session.is_none().then_some(self.prompt);
        let question = question(reason, task, activity);
        for _ in 0..TRIES {
            let turn = tokio::select! {
                () = self.cancel.cancelled() => break,
                turn = self.report_turn(&question, session) => turn,
            };
            let Some(turn) = turn else {
                break;
            };
            answered.bytes += turn.bytes;
            if let Some(tokens) = turn.tokens {
                answered.tokens = Some(answered.tokens.unwrap_or(0).saturating_add(tokens));
            }
            if turn.quota {
                answered.reply = report::Asked::Quota;
                break;
            }
            if let Some(answer) = turn.answer {
                let done = report::complete(reason, &answer);
                answered.reply = report::Asked::Reply(answer);
                if done {
                    break;
                }
            }
            if turn.hung {
                break;
            }
        }
        answered
    }

    async fn report_turn(&self, question: &str, session: Option<&str>) -> Option<Turn> {
        let backend = self.config.backend(self.model);
        let mut args: Vec<String> = resume_args(self.model, &backend.args, session)
            .iter()
            .map(|arg| match prompt_prefix(arg) {
                Some(prefix) => format!("{prefix}{question}"),
                None => arg.clone(),
            })
            .collect();
        self.pin(&mut args);
        let mut child = match self.command(&args, &[]).spawn() {
            Ok(child) => child,
            Err(error) => {
                tracing::warn!(%error, "Could not ask the worker for its failure report");
                return None;
            }
        };
        let stdin = child.stdin().take();
        let stdout = child.stdout().take()?;
        let stderr = child.stderr().take()?;
        let limit = LIMIT.min(Duration::from_secs(self.config.routing.timeout_seconds));
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let finished = time::timeout(limit, async {
            let send = async {
                if let Some(mut pipe) = stdin {
                    pipe.write_all(question.as_bytes()).await?;
                    pipe.shutdown().await?;
                }
                std::io::Result::Ok(())
            };
            tokio::join!(send, drain(stdout, &mut out), drain(stderr, &mut err))
        })
        .await;
        let hung = finished.is_err();
        if hung {
            tracing::warn!("The worker did not answer the failure report request in time");
        }
        if let Err(error) = child.start_kill() {
            tracing::debug!(%error, "The report request had already exited");
        }
        let mut inspector = StdoutInspector::default();
        let mut tokens = TokenCounter::default();
        tokens.push(self.model, &out);
        tokens.finish_line(self.model);
        let mut quota = inspector.push(self.model, &out);
        quota |= inspector.finish_line(self.model);
        quota |= QUOTA_MESSAGE.is_match(&err);
        Some(Turn {
            answer: inspector.final_answer,
            quota,
            tokens: tokens.total,
            bytes: (out.len() + err.len()) as u64,
            hung,
        })
    }
}

async fn drain(mut pipe: impl AsyncRead + Unpin, into: &mut Vec<u8>) {
    let mut buffer = [0; 8192];
    while let Ok(count) = pipe.read(&mut buffer).await {
        if count == 0 || into.len() > MAX_EVENT_LINE {
            break;
        }
        into.extend_from_slice(&buffer[..count]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn each_cli_reopens_its_own_session_without_write_access() {
        let codex = args(&["exec", "--sandbox", "workspace-write", "--json", "-"]);
        assert_eq!(
            resume_args(Backend::Codex, &codex, Some("t1")),
            args(&[
                "exec",
                "--sandbox",
                "read-only",
                "--json",
                "resume",
                "t1",
                "-"
            ])
        );
        let claude = resume_args(Backend::Claude, &args(&["--print"]), Some("s1"));
        assert!(claude.ends_with(&args(&["--resume", "s1"])), "{claude:?}");
        let agy = args(&["--dangerously-skip-permissions", "--print={prompt}"]);
        assert_eq!(
            resume_args(Backend::Agy, &agy, Some("c1")),
            args(&["--print={prompt}", "--conversation", "c1"])
        );
        assert_eq!(
            resume_args(Backend::Opencode, &args(&["run", "{prompt}"]), Some("o1")),
            args(&["run", "--session", "o1", "{prompt}"])
        );
    }
}
