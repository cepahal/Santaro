mod ask;

use crate::token_usage::TokenCounter;
use crate::{
    config::{Backend, Config, prompt_prefix},
    db::{Checkpoint, Db, now},
    flow::{self, Chain, Layer},
    keegan::{self, Access, Keegan},
    observed::{self, Observed},
    report,
};
use anyhow::{Context, Result};
use process_wrap::tokio::{CommandWrap, KillOnDrop};
use regex::bytes::Regex;
use serde_json::Value;
use std::{
    collections::VecDeque, ffi::OsStr, io::ErrorKind, path::Path, process::Stdio, sync::LazyLock,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
    time::{self, Instant, MissedTickBehavior},
};
use tokio_util::sync::CancellationToken;

pub const NO_COMMANDS: &str = "\n\nThis CLI runs unattended without permission to run shell commands, so do not try to run any (no tests, installs, builds, docker, or servers). Make the code and file changes only. In your final answer, list under \"Commands to verify\" the exact commands the orchestrator should run, in order. Report SANTARO_STATUS: COMPLETE when the requested file changes are done.";

static QUOTA_MESSAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)\b(?:429|rate[ -]limit(?:ed| exceeded)?|usage limit|usage_limit_reached|quota exceeded|resource_exhausted|spend cap)\b")
        .expect("valid quota regex")
});

#[derive(Clone, Debug)]
pub struct Progress {
    pub model: Backend,
    pub output_bytes: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Completed,
    Incomplete,
    Failed,
    RateLimited,
    TimedOut,
    Cancelled,
}

impl Outcome {
    pub fn status(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Incomplete => "incomplete",
            Self::Failed | Self::RateLimited | Self::Cancelled => "failed",
            Self::TimedOut => "timed_out",
        }
    }
}

struct Tail {
    bytes: VecDeque<u8>,
    length: u64,
    limit: usize,
    scan: Vec<u8>,
    pending: Vec<u8>,
}

impl Tail {
    fn new(limit: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            length: 0,
            limit,
            scan: Vec::new(),
            pending: Vec::new(),
        }
    }

    fn push(&mut self, bytes: &[u8], scan_quota: bool) -> bool {
        self.length += bytes.len() as u64;
        self.pending.extend_from_slice(bytes);
        let found = if scan_quota {
            self.scan.extend_from_slice(bytes);
            let matched = QUOTA_MESSAGE.is_match(&self.scan);
            let keep = self.scan.len().saturating_sub(64);
            self.scan.drain(..keep);
            matched
        } else {
            false
        };

        let first = bytes.len().saturating_sub(self.limit);
        let bytes = &bytes[first..];
        let excess = (self.bytes.len() + bytes.len()).saturating_sub(self.limit);
        self.bytes.drain(..excess);
        self.bytes.extend(bytes);
        found
    }
}

pub struct Run<'a> {
    pub request: &'a crate::router::RouteRequest,
    pub db: &'a Db,
    pub config: &'a Config,
    pub binary: &'a Path,
    pub child_path: &'a OsStr,
    pub model: Backend,
    pub attempt: i64,
    pub prompt: &'a str,
    pub working_dir: &'a Path,
    pub progress: &'a watch::Sender<Option<Progress>>,
    pub cancel: &'a CancellationToken,
    pub worker: Option<&'a WorkerLink>,
    pub account: Option<&'a crate::config::Account>,
    pub isolated_from: Option<&'a Path>,
    pub model_name: Option<&'a str>,
}

pub fn validate_model_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty()
        || name.len() > 128
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '/' | '-'))
    {
        return Err("model_name must be 1-128 characters from [A-Za-z0-9._:/-]");
    }
    Ok(())
}

fn model_args(model: Backend, name: &str, args: &mut Vec<String>) {
    match model {
        Backend::Codex => {
            let at = usize::from(args.first().is_some_and(|arg| arg == "exec"));
            args.splice(at..at, ["-m".to_string(), name.to_string()]);
        }
        Backend::Claude | Backend::Opencode => {
            args.push("--model".into());
            args.push(name.into());
        }
        Backend::Agy | Backend::Ollama => {}
    }
}

fn opencode_pin(args: &[String]) -> Option<String> {
    let model = args
        .windows(2)
        .rev()
        .find(|pair| pair[0] == "-m" || pair[0] == "--model")
        .map(|pair| pair[1].as_str())?;
    Some(serde_json::json!({ "model": model, "small_model": model }).to_string())
}

pub struct WorkerLink {
    pub task_id: String,
    pub orchestrator_id: Option<String>,
    pub depth: u8,
    pub max_depth: u8,
    pub chain: Option<Chain>,
}

impl WorkerLink {
    pub fn delegates(&self, model: Backend) -> bool {
        match &self.chain {
            Some(chain) => chain.target(self.depth, model).is_some(),
            None => self.depth < self.max_depth,
        }
    }

    fn layers(&self) -> usize {
        self.chain
            .as_ref()
            .map_or(usize::from(self.max_depth), Chain::layers)
    }

    fn below(&self, model: Backend) -> Layer {
        let local = Layer {
            backend: Backend::Ollama,
            model: None,
        };
        match &self.chain {
            Some(chain) => chain.target(self.depth, model).cloned().unwrap_or(local),
            None => local,
        }
    }

    fn targets(&self, model: Backend) -> String {
        if let Some(chain) = &self.chain {
            let below = self.below(model);
            let size = if below.backend.is_local() {
                "the local model, which is small: give it one concrete, well-specified piece of work and list every file it edits in `files`, because it can write nothing else"
            } else {
                "the next agent in the flow"
            };
            let fallback = chain
                .open(self.depth)
                .into_iter()
                .filter(|layer| **layer != below && layer.backend.is_local())
                .map(|layer| {
                    format!(
                        "; small mechanical pieces may also go to {}",
                        layer.describe()
                    )
                })
                .collect::<String>();
            return format!("{size} ({}){fallback}", below.describe());
        }
        if self.depth + 1 >= self.max_depth {
            "the local model only (preferred_model=\"ollama\"; it cannot delegate further)".into()
        } else {
            let others = [Backend::Codex, Backend::Agy, Backend::Claude]
                .into_iter()
                .filter(|other| *other != model)
                .map(Backend::name)
                .collect::<Vec<_>>()
                .join(" or ");
            format!(
                "{others} (each may hand pieces on to the local model), or the local model directly (preferred_model=\"ollama\")"
            )
        }
    }
}

const SHARED_RULES: &str = "The local model opens files of at most 32,000 bytes and sees only your subtask text and the files it opens. Give it one exact change in one or two small files and state the expected result. Keep changes to larger files for yourself or a larger agent. List the files each subtask edits in `files`, files it only reads in `reads`, and files it may touch later in `intents`; Santaro leases those claims, runs overlapping writers in isolated worktrees and merges them back, and reports a `conflict` status when a merge needs a person. Your own run stays responsible for the result: check what subtasks return before you report COMPLETE.";

fn worker_tools(
    model: Backend,
    worker: &WorkerLink,
    working_dir: &Path,
    run_commands: bool,
) -> String {
    let brief = format!(
        "## You can delegate\n\nYou are layer {} of {} in this task's delegation flow, and there is an agent below you: {}. Use it. Before you start, split the task and hand it every self-contained part (a separate file, tests, boilerplate, mechanical edits, lookups); keep design decisions and review for yourself.",
        worker.depth,
        worker.layers(),
        worker.targets(model)
    );
    let how = if matches!(model, Backend::Codex | Backend::Agy) {
        let exe = router_exe().display().to_string();
        let dir = working_dir.display();
        let flags = if model == Backend::Codex || worker.chain.is_some() {
            worker.below(model).flags()
        } else {
            "[--model ollama|codex|claude]".into()
        };
        let verify = if model == Backend::Codex {
            ""
        } else {
            " [--verify \"<test command>\"]"
        };
        format!(
            "To delegate, write the subtask to a file, then run from your shell: `& \"{exe}\" delegate --dir \"{dir}\" --prompt-file <file> {flags} [--files a,b] [--reads c,d] [--intents e] [--read-only]{verify}`. It runs outside your sandbox, blocks until the subtask finishes and prints its digest as JSON."
        )
    } else {
        let checks = if run_commands {
            " Send verification commands (tests, builds, typecheck) to run_local, which a cheap local model runs and summarizes."
        } else {
            ""
        };
        format!(
            "To delegate, use your Santaro MCP tools: route_task (async_mode=true), then wait_for_tasks.{checks}"
        )
    };
    format!("{brief} {how} {SHARED_RULES}\n\n## Your task\n\n")
}

fn router_exe() -> std::path::PathBuf {
    std::env::var_os("SANTARO_LAUNCHER")
        .map(|launcher| {
            std::path::PathBuf::from(launcher).with_file_name(if cfg!(windows) {
                "santaro-router.exe"
            } else {
                "santaro-router"
            })
        })
        .filter(|path| path.is_file())
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| "santaro-router".into())
}

fn isolation_note() -> &'static str {
    "\n\nOther agents are editing the same files at the same time, so you work in a private copy of the project: your current working directory. Read and edit files only inside it, using paths under it, never another copy of the project. When you finish, Santaro merges your changes back; do not commit."
}

impl Run<'_> {
    fn pin(&self, args: &mut Vec<String>) {
        if let Some(name) = self.model_name {
            model_args(self.model, name, args);
        }
        if self.model == Backend::Opencode && !args.iter().any(|arg| arg == "--dir") {
            let at = usize::from(args.first().is_some_and(|arg| arg == "run"));
            args.splice(
                at..at,
                ["--dir".to_string(), self.working_dir.display().to_string()],
            );
        }
    }

    fn command(&self, args: &[String], extra: &[(String, String)]) -> CommandWrap {
        let backend = self.config.backend(self.model);
        let cap = self.config.routing.worker_context_tokens;
        let mut command = CommandWrap::with_new(self.binary, |command| {
            command
                .args(args)
                .current_dir(self.working_dir)
                .env("PWD", self.working_dir);
            if self.model == Backend::Codex {
                command
                    .env_remove("CODEX_WINDOWS_REGISTERED_CORE")
                    .env_remove("CODEX_WINDOWS_SANDBOX_PACKAGE_FAMILY")
                    .env_remove("CODEX_THREAD_ID")
                    .env_remove("CODEX_SESSION_ID")
                    .env_remove("CODEX_MCP_PARENT_PID")
                    .env_remove("CODEX_MCP_PARENT_BINDING");
            }
            for (key, value) in extra {
                command.env(key, value);
            }
            command.env("PATH", self.child_path);
            command.env_remove(flow::RECEIPT_VAR);
            if self.model == Backend::Claude {
                command.env("CLAUDE_CODE_AUTO_COMPACT_WINDOW", cap.to_string());
            }
            if let Some(pin) = (self.model == Backend::Opencode)
                .then(|| opencode_pin(args))
                .flatten()
            {
                command.env("OPENCODE_CONFIG_CONTENT", pin);
            }
            if let (Some(account), Some(var)) =
                (self.account, crate::accounts::home_var(self.model))
            {
                command.env(var, &account.home);
            }
            command
                .stdin(if backend.stdin_prompt {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        });
        #[cfg(unix)]
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        #[cfg(windows)]
        command.wrap(process_wrap::tokio::JobObject);
        command.wrap(KillOnDrop);
        command
    }

    pub async fn execute(self) -> Result<Outcome> {
        let evidence =
            crate::evidence::Snapshot::capture(self.request, self.working_dir, self.config);
        let backend = self.config.backend(self.model);
        let routing = &self.config.routing;
        let started = Instant::now();
        let with_note;
        let prompt = if backend.run_commands {
            self.prompt
        } else {
            with_note = format!("{}{NO_COMMANDS}", self.prompt);
            &with_note
        };
        let guidance = if self.request.read_only {
            "\nRead-only task. Do not create, modify or delete files.".to_owned()
        } else {
            format!(
                "\nDeclared edit paths (empty means project): {:?}. Read-only inputs: {:?}.",
                self.request.files, self.request.reads
            )
        };
        let with_claims = format!("{prompt}{guidance}");
        let prompt = &with_claims[..];
        let mut tokens = TokenCounter::default();
        let mut inspector = StdoutInspector::default();
        let mut stdout = Tail::new(routing.output_bytes_per_stream);
        let mut stderr = Tail::new(routing.output_bytes_per_stream);
        let checkpoint = |stdout: &Tail, stderr: &Tail| {
            let estimate = backend.estimate(
                self.prompt.len() as u64 + stdout.length,
                started.elapsed().as_secs_f64(),
            );
            (stdout.length, stderr.length, estimate)
        };
        let with_tools;
        let delegating = self.worker.filter(|worker| {
            worker.delegates(self.model)
                && (backend.run_commands || self.model == Backend::Claude)
                && !self.request.read_only
        });
        let knowledge = Keegan::for_dir(&self.request.working_dir);
        let keegan = match &knowledge {
            Some(keegan) => {
                keegan_note(keegan, self.model, backend.run_commands, self.prompt).await
            }
            None => String::new(),
        };
        let isolated = self.isolated_from;
        let prompt = if delegating.is_some() || isolated.is_some() || !keegan.is_empty() {
            let tools = delegating
                .map(|worker| {
                    worker_tools(self.model, worker, self.working_dir, backend.run_commands)
                })
                .unwrap_or_default();
            let isolation = if isolated.is_some() {
                isolation_note()
            } else {
                ""
            };
            with_tools = format!("{tools}{prompt}{isolation}{keegan}");
            &with_tools
        } else {
            prompt
        };
        let with_place;
        let prompt = if self.model.is_local() {
            with_place = format!(
                "{prompt}\n\nYour working directory is `{}`. Create and edit files there, using that absolute path.",
                self.working_dir.display()
            );
            &with_place
        } else {
            prompt
        };
        let mut args: Vec<String> = backend
            .args
            .iter()
            .map(|arg| match prompt_prefix(arg) {
                Some(prefix) => format!("{prefix}{prompt}"),
                None => arg.clone(),
            })
            .collect();
        let cap = routing.worker_context_tokens;
        if self.model == Backend::Claude {
            claude_args(
                delegating,
                knowledge.as_ref(),
                backend.run_commands,
                &mut args,
            );
        }
        if self.model == Backend::Codex && args.iter().any(|arg| arg == "exec") {
            let home = self
                .account
                .map(|account| account.home.clone())
                .or_else(codex_home);
            let mut extra = vec![
                "--config".to_owned(),
                format!("model_auto_compact_token_limit={cap}"),
            ];
            if let Some(keegan) = &knowledge {
                extra.extend(keegan.codex_args(home.as_deref()));
            }
            let at = usize::from(args.first().is_some_and(|arg| arg == "exec"));
            args.splice(at..at, extra);
        }
        self.pin(&mut args);
        let relay = match delegating.filter(|_| self.model == Backend::Codex && routing.codex_relay)
        {
            Some(worker) => Some(
                crate::relay::Relay::start(
                    router_exe(),
                    self.working_dir.to_path_buf(),
                    worker_env(self.model, worker),
                    self.request
                        .verify
                        .as_ref()
                        .map(|command| crate::relay::ParentCheck {
                            files: self.request.files.clone(),
                            reads: self.request.reads.clone(),
                            command: command.clone(),
                        }),
                )
                .await?,
            ),
            None => None,
        };
        let mut agy_env = delegating
            .filter(|_| matches!(self.model, Backend::Agy | Backend::Codex))
            .map(|worker| worker_env(self.model, worker))
            .unwrap_or_default();
        if let Some(relay) = &relay {
            agy_env.extend(relay.env());
        }
        let mut command = self.command(&args, &agy_env);

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let reason = format!(
                    "Could not launch {} at {}: {error}. Check [backends.{}].binary in the Santaro config.",
                    self.model.name(),
                    self.binary.display(),
                    self.model.name(),
                );
                self.db.finish_attempt(
                    self.attempt,
                    &Checkpoint {
                        stdout: &[],
                        stderr: &[],
                        stdout_bytes: 0,
                        stderr_bytes: 0,
                        estimate: 0.0,
                        stdout_chunk: &[],
                        stderr_chunk: &[],
                        tokens: None,
                    },
                    "failed",
                    None,
                    Some(&report::attach(self.model.name(), "failed", &reason, "")),
                    Some(routing.failure_backoff_seconds as i64),
                )?;
                return Ok(Outcome::Failed);
            }
        };
        let mut stdout_pipe = child.stdout().take().context("stdout pipe unavailable")?;
        let mut stderr_pipe = child.stderr().take().context("stderr pipe unavailable")?;
        let mut child_stdin = child.stdin().take();
        let send_prompt = async {
            if let Some(mut pipe) = child_stdin.take() {
                pipe.write_all(prompt.as_bytes()).await?;
                pipe.shutdown().await?;
            }
            std::io::Result::Ok(())
        };
        tokio::pin!(send_prompt);
        let mut input_pending = true;
        let mut stdout_buffer = [0; 8192];
        let mut stderr_buffer = [0; 8192];
        let (mut stdout_open, mut stderr_open) = (true, true);
        let mut exit = None;
        let mut terminal: Option<(Outcome, String)> = None;
        let mut rate_grace = None;
        let mut killed = false;
        let mut drain: Option<Instant> = None;
        let mut deadline = started + Duration::from_secs(routing.timeout_seconds);
        let interval = Duration::from_secs(routing.checkpoint_seconds);
        let mut ticker = time::interval_at(started + interval, interval);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        self.progress.send_replace(Some(Progress {
            model: self.model,
            output_bytes: 0,
        }));

        while exit.is_none() || stdout_open || stderr_open {
            let mut rate_limit = false;
            let mut flush = false;
            tokio::select! {
                result = &mut send_prompt, if input_pending => {
                    input_pending = false;
                    if let Err(error) = result
                        && error.kind() != ErrorKind::BrokenPipe && terminal.is_none()
                    {
                        terminal = Some((Outcome::Failed, format!("Writing prompt: {error}")));
                        deadline = Instant::now();
                    }
                }
                result = stdout_pipe.read(&mut stdout_buffer), if stdout_open => {
                    match result {
                        Ok(0) => stdout_open = false,
                        Ok(count) => {
                            let chunk = &stdout_buffer[..count];
                            tokens.push(self.model, chunk);
                            rate_limit = inspector.push(self.model, chunk);
                            stdout.push(chunk, false);
                            if inspector.context > cap && terminal.is_none() {
                                terminal = Some((Outcome::Incomplete, format!(
                                    "Stopped at the {cap}-token context cap ({} in context). Split this into smaller tasks.",
                                    inspector.context
                                )));
                                deadline = Instant::now();
                            }
                        }
                        Err(error) => {
                            stdout_open = false;
                            if terminal.is_none() {
                                terminal = Some((Outcome::Failed, format!("Reading stdout: {error}")));
                                deadline = Instant::now();
                            }
                        }
                    }
                }
                result = stderr_pipe.read(&mut stderr_buffer), if stderr_open => {
                    match result {
                        Ok(0) => stderr_open = false,
                        Ok(count) => {
                            let chunk = &stderr_buffer[..count];
                            inspector.stderr(chunk);
                            rate_limit = stderr.push(chunk, true);
                        }
                        Err(error) => {
                            stderr_open = false;
                            if terminal.is_none() {
                                terminal = Some((Outcome::Failed, format!("Reading stderr: {error}")));
                                deadline = Instant::now();
                            }
                        }
                    }
                }
                result = child.inner_mut().inner_mut().wait(), if exit.is_none() && !killed => {
                    match result {
                        Ok(status) => {
                            exit = Some(status);
                            drain = Some(Instant::now() + PIPE_DRAIN);
                        }
                        Err(error) => {
                            terminal.get_or_insert_with(|| (Outcome::Failed, format!("Waiting for CLI: {error}")));
                            deadline = Instant::now();
                        }
                    }
                }
                () = self.cancel.cancelled(), if !killed && !matches!(&terminal, Some((Outcome::Cancelled, _))) => {
                    terminal = Some((Outcome::Cancelled, "Request cancelled".into()));
                    deadline = Instant::now();
                }
                () = time::sleep_until(rate_grace.unwrap_or(deadline).min(deadline)) => {
                    if killed { break; }
                    if terminal.is_none() {
                        terminal = Some((Outcome::TimedOut, "CLI exceeded the configured execution timeout".into()));
                    }
                    if let Err(error) = child.start_kill() {
                        tracing::debug!(%error, "CLI process group was already gone or could not be killed");
                    }
                    killed = true;
                    rate_grace = None;
                    deadline = Instant::now() + Duration::from_secs(1);
                }
                () = time::sleep_until(drain.unwrap_or(deadline)), if drain.is_some() => {
                    drain = None;
                    if stdout_open || stderr_open {
                        tracing::warn!("CLI exited but a leftover process still holds its output; stopping it");
                        if let Err(error) = child.start_kill() {
                            tracing::debug!(%error, "Leftover CLI processes were already gone");
                        }
                        stdout_open = false;
                        stderr_open = false;
                    }
                }
                _ = ticker.tick() => flush = true,
            }
            if flush || stdout.pending.len() + stderr.pending.len() >= 64 * 1024 {
                let (stdout_bytes, stderr_bytes, estimate) = checkpoint(&stdout, &stderr);
                self.db.checkpoint(
                    self.attempt,
                    &Checkpoint {
                        stdout: stdout.bytes.make_contiguous(),
                        stderr: stderr.bytes.make_contiguous(),
                        stdout_bytes,
                        stderr_bytes,
                        estimate,
                        stdout_chunk: &stdout.pending,
                        stderr_chunk: &stderr.pending,
                        tokens: tokens.total,
                    },
                )?;
                stdout.pending.clear();
                stderr.pending.clear();
                self.progress.send_replace(Some(Progress {
                    model: self.model,
                    output_bytes: stdout_bytes + stderr_bytes,
                }));
            }
            if rate_limit && terminal.is_none() {
                terminal = Some((
                    Outcome::RateLimited,
                    "CLI reported a rate or quota limit".into(),
                ));
                rate_grace = Some(Instant::now() + Duration::from_millis(300));
            }
        }

        if killed && exit.is_none() {
            exit = time::timeout(Duration::from_millis(500), child.wait())
                .await
                .ok()
                .and_then(Result::ok);
        }
        tokens.finish_line(self.model);
        if inspector.finish_line(self.model) && terminal.is_none() {
            terminal = Some((
                Outcome::RateLimited,
                "CLI reported a rate or quota limit".into(),
            ));
        }
        let (outcome, reason) = match terminal {
            Some((outcome, reason)) => (outcome, Some(reason)),
            None => match exit {
                Some(status) if status.success() => {
                    match classify_completion(
                        inspector.final_answer.as_deref(),
                        inspector.has_denied_actions,
                    ) {
                        None => (Outcome::Completed, None),
                        Some(reason) => (
                            Outcome::Incomplete,
                            Some(match inspector.denial_summary(self.model) {
                                Some(denied) => format!("{denied}\n{reason}"),
                                None => reason,
                            }),
                        ),
                    }
                }
                Some(status) => (Outcome::Failed, Some(format!("CLI exited with {status}"))),
                None => (Outcome::Failed, Some("CLI exit status unavailable".into())),
            },
        };
        let (outcome, reason) = if outcome == Outcome::Completed {
            let check = async {
                evidence?.check(self.request, self.working_dir, self.config)?;
                if let Some(command) = &self.request.verify {
                    let output = crate::local::verify(
                        self.db,
                        self.config,
                        self.child_path,
                        command,
                        self.working_dir,
                    )
                    .await?;
                    stdout.push(
                        format!(
                            "\n{}\n",
                            serde_json::json!({"type":"verification","output":output})
                        )
                        .as_bytes(),
                        false,
                    );
                }
                Ok::<_, anyhow::Error>(())
            };
            tokio::select! {
                () = self.cancel.cancelled() => (Outcome::Cancelled,Some("Request cancelled".into())),
                result = check => match result {
                    Ok(()) => (outcome,reason),
                    Err(err) => (Outcome::Incomplete,Some(format!("{err:#}"))),
                }
            }
        } else {
            (outcome, reason)
        };
        let reason = if outcome == Outcome::RateLimited && self.model == Backend::Agy {
            String::from_utf8_lossy(stdout.bytes.make_contiguous())
                .lines()
                .rev()
                .find_map(|line| {
                    let event: Value = serde_json::from_str(line).ok()?;
                    if event["event"] != "result" {
                        return None;
                    }
                    event["result"]["error"].as_str().map(|detail| {
                        format!(
                            "agy quota: {}",
                            detail.chars().take(500).collect::<String>()
                        )
                    })
                })
                .or(reason)
        } else {
            reason
        };
        let mut estimate_asked = 0.0;
        let mut tokens_asked = None;
        let mut asked = report::Asked::No;
        if outcome == Outcome::RateLimited {
            asked = report::Asked::Quota;
        } else if let Some(why) = reason
            .as_deref()
            .filter(|_| !matches!(outcome, Outcome::Completed | Outcome::Cancelled))
        {
            let seen =
                crate::digest::read(&String::from_utf8_lossy(stdout.bytes.make_contiguous()));
            if !report::complete(why, seen.answer.as_deref().unwrap_or_default()) {
                let asking = Instant::now();
                let answered = self
                    .ask_for_report(why, inspector.session.as_deref(), seen.activity.as_deref())
                    .await;
                estimate_asked = backend.estimate(answered.bytes, asking.elapsed().as_secs_f64());
                tokens_asked = answered.tokens;
                asked = answered.reply;
            }
        }
        let spent = matches!(asked, report::Asked::Quota);
        let cooled = if spent { Outcome::RateLimited } else { outcome };
        let cooldown = match cooled {
            Outcome::RateLimited if self.account.is_some() => {
                let account = self.account.expect("checked");
                self.db.set_cooldown(
                    &crate::accounts::key(self.model, account),
                    now() + routing.quota_backoff_seconds as i64,
                )?;
                None
            }
            Outcome::RateLimited => Some(routing.quota_backoff_seconds as i64),
            Outcome::Failed | Outcome::TimedOut => Some(routing.failure_backoff_seconds as i64),
            Outcome::Completed | Outcome::Incomplete | Outcome::Cancelled => None,
        };
        let reason = reason.map(|reason| match outcome {
            Outcome::Completed => reason,
            _ => report::attach_asked(
                self.model.name(),
                outcome.status(),
                &reason,
                &String::from_utf8_lossy(stdout.bytes.make_contiguous()),
                &asked,
            ),
        });
        let (stdout_bytes, stderr_bytes, estimate) = checkpoint(&stdout, &stderr);
        let estimate = estimate + estimate_asked;
        let total = match (tokens.total, tokens_asked) {
            (None, None) => None,
            (ran, asked) => Some(ran.unwrap_or(0).saturating_add(asked.unwrap_or(0))),
        };
        self.db.finish_attempt(
            self.attempt,
            &Checkpoint {
                stdout: stdout.bytes.make_contiguous(),
                stderr: stderr.bytes.make_contiguous(),
                stdout_bytes,
                stderr_bytes,
                estimate,
                stdout_chunk: &stdout.pending,
                stderr_chunk: &stderr.pending,
                tokens: total,
            },
            outcome.status(),
            exit.and_then(|status| status.code()),
            reason.as_deref(),
            cooldown,
        )?;
        if self.account.is_none()
            && let Some(reading) = self.reading(&inspector)
        {
            self.db.observe(self.model.name(), now(), &reading)?;
        }
        Ok(outcome)
    }

    fn reading(&self, inspector: &StdoutInspector) -> Option<Observed> {
        match self.model {
            Backend::Claude => inspector.observed.clone(),
            Backend::Codex => {
                let thread = inspector.session.as_deref()?;
                let sessions = observed::codex_sessions_dir()?;
                observed::codex_latest_for(&sessions, thread).map(|(_, reading)| reading)
            }
            Backend::Agy | Backend::Opencode | Backend::Ollama => None,
        }
    }
}

fn worker_env(model: Backend, worker: &WorkerLink) -> Vec<(String, String)> {
    let mut env = vec![
        ("SANTARO_WORKER_TASK".to_string(), worker.task_id.clone()),
        ("SANTARO_DEPTH".into(), worker.depth.to_string()),
        ("SANTARO_PARENT_BACKEND".into(), model.name().into()),
    ];
    if let Some(id) = &worker.orchestrator_id {
        env.push(("SANTARO_ORCHESTRATOR_ID".into(), id.clone()));
    }
    if let Ok(path) = crate::config::Config::path()
        && path.is_file()
    {
        env.push(("SANTARO_CONFIG".into(), path.display().to_string()));
    }
    for key in [
        "USERPROFILE",
        "HOME",
        "LOCALAPPDATA",
        "APPDATA",
        "PATH",
        "SystemRoot",
    ] {
        if let Ok(value) = std::env::var(key) {
            env.push((key.into(), value));
        }
    }
    if let Some(chain) = &worker.chain {
        env.push((flow::CHAIN_VAR.into(), chain.text()));
    }
    env
}

const DELEGATION_TOOLS: [&str; 5] = [
    "route_task",
    "wait_for_tasks",
    "get_task_status",
    "cancel_task",
    "list_claims",
];

fn claude_args(
    worker: Option<&WorkerLink>,
    keegan: Option<&Keegan>,
    run_commands: bool,
    args: &mut Vec<String>,
) {
    let mut servers = serde_json::Map::new();
    let mut allowed = Vec::new();
    if let Some(worker) = worker
        && let Ok(exe) = crate::discovery::launcher_exe()
    {
        let env: serde_json::Map<String, Value> = worker_env(Backend::Claude, worker)
            .into_iter()
            .map(|(key, value)| (key, Value::String(value)))
            .collect();
        servers.insert(
            "santaro".into(),
            serde_json::json!({ "command": exe.to_string_lossy(), "env": env }),
        );
        allowed.extend(
            DELEGATION_TOOLS
                .iter()
                .chain(run_commands.then_some(&"run_local"))
                .map(|tool| format!("mcp__santaro__{tool}")),
        );
    }
    if let Some(server) = keegan.and_then(Keegan::claude_server) {
        servers.insert(keegan::SERVER.into(), server);
        allowed.extend(keegan::claude_read_tools());
    }
    if !servers.is_empty() {
        args.push("--mcp-config".into());
        args.push(serde_json::json!({ "mcpServers": servers }).to_string());
        args.push("--allowedTools".into());
        args.push(allowed.join(","));
    }
    if keegan.is_some() {
        let config = user_home().map(|home| home.join(".claude.json"));
        args.push("--disallowedTools".into());
        args.push(keegan::claude_write_tools(config.as_deref()).join(","));
    }
}

fn user_home() -> Option<std::path::PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(Into::into)
}

pub(crate) fn codex_home() -> Option<std::path::PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(Into::into)
        .or_else(|| user_home().map(|home| home.join(".codex")))
}

async fn keegan_note(keegan: &Keegan, model: Backend, run_commands: bool, task: &str) -> String {
    if matches!(model, Backend::Codex | Backend::Claude) {
        return keegan.hint(&Access::Tool);
    }
    if run_commands && model == Backend::Agy {
        return keegan.hint(&Access::Shell);
    }
    if keegan.project().is_none() {
        return String::new();
    }
    match keegan.lookup(task).await {
        Ok(answer) => keegan.hint(&Access::Answer(answer)),
        Err(error) => {
            tracing::warn!(%error, "Keegan lookup failed");
            keegan.hint(&Access::Answer(format!("(the lookup failed: {error:#})")))
        }
    }
}

const PIPE_DRAIN: Duration = Duration::from_secs(2);

const MAX_EVENT_LINE: usize = 2 * 1024 * 1024;
const MAX_REASON: usize = 4096;

const MAX_DENIALS: usize = 8;

#[derive(Default)]
struct StdoutInspector {
    line: Vec<u8>,
    skip_line: bool,
    final_answer: Option<String>,
    has_denied_actions: bool,
    denials: Vec<String>,
    observed: Option<Observed>,
    session: Option<String>,
    stderr_tail: String,
    opencode_message: Option<String>,
    context: u64,
}

impl StdoutInspector {
    fn deny(&mut self, what: String) {
        let what = what.trim().chars().take(160).collect::<String>();
        if !what.is_empty() && self.denials.len() < MAX_DENIALS && !self.denials.contains(&what) {
            self.denials.push(what);
        }
    }

    fn stderr(&mut self, chunk: &[u8]) {
        self.stderr_tail.push_str(&String::from_utf8_lossy(chunk));
        if self.stderr_tail.len() > 16 * 1024 {
            let cut = self
                .stderr_tail
                .ceil_char_boundary(self.stderr_tail.len() - 8 * 1024);
            self.stderr_tail.drain(..cut);
        }
        if self.stderr_tail.contains("approval request failed")
            || self.stderr_tail.contains("headless mode cannot prompt")
        {
            self.has_denied_actions = true;
        }
    }

    fn denial_summary(&self, model: Backend) -> Option<String> {
        if self.denials.is_empty() && !self.has_denied_actions {
            return None;
        }
        let what = if self.denials.is_empty() {
            "shell commands".to_string()
        } else {
            self.denials
                .iter()
                .map(|item| format!("`{item}`"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        Some(format!(
            "PERMISSION_DENIED: {}'s permission mode refused {what}. It runs unattended and cannot ask for approval. Run the commands with run_local, or allow commands in this backend's Santaro config args.",
            model.name()
        ))
    }

    fn push(&mut self, model: Backend, chunk: &[u8]) -> bool {
        let mut rate_limit = false;
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            if !self.skip_line {
                if self.line.len() + part.len() <= MAX_EVENT_LINE {
                    self.line.extend_from_slice(part);
                } else {
                    self.line.clear();
                    self.skip_line = true;
                }
            }
            if part.ends_with(b"\n") && self.finish_line(model) {
                rate_limit = true;
            }
        }
        rate_limit
    }

    fn finish_line(&mut self, model: Backend) -> bool {
        let mut rate_limit = false;
        if !self.skip_line
            && let Ok(record) = serde_json::from_slice::<Value>(&self.line)
        {
            if is_quota_event(model, &record) {
                rate_limit = true;
            }
            self.extract_completion(model, &record);
            if let Some(id) = session_id(model, &record) {
                self.session = Some(id);
            }
        }
        self.line.clear();
        self.skip_line = false;
        rate_limit
    }

    fn extract_completion(&mut self, model: Backend, record: &Value) {
        if model == Backend::Agy {
            let usage = &record["step_update"]["usage"];
            let held = usage["input_tokens"].as_u64().unwrap_or(0)
                + usage["cache_read_tokens"].as_u64().unwrap_or(0);
            self.context = self.context.max(held);
        }
        match model {
            Backend::Claude if record["type"].as_str() == Some("rate_limit_event") => {
                if let Some(reading) = observed::claude(record) {
                    self.observed = Some(reading);
                }
            }
            Backend::Claude
                if record["type"].as_str() == Some("system")
                    && record["subtype"].as_str() == Some("permission_denied") =>
            {
                self.has_denied_actions = true;
                let message = record["message"].as_str().unwrap_or("");
                let target = message
                    .rsplit_once("requires approval: ")
                    .map(|(_, command)| command.to_string())
                    .unwrap_or_else(|| {
                        record["tool_name"].as_str().unwrap_or("a tool").to_string()
                    });
                self.deny(target);
            }
            Backend::Agy
                if record["event"].as_str() == Some("step_update")
                    && record["step_update"]["state"].as_str() == Some("ERROR") =>
            {
                let info = &record["step_update"]["tool_info"];
                let message = info["error"]["message"].as_str().unwrap_or("");
                if message.contains("permission") && message.contains("denied") {
                    self.has_denied_actions = true;
                    let command = info["parameters"]["CommandLine"]
                        .as_str()
                        .or_else(|| info["name"].as_str())
                        .unwrap_or("a tool");
                    self.deny(command.to_string());
                }
            }
            Backend::Claude if record["type"].as_str() == Some("result") => {
                if let Some(text) = record["result"].as_str() {
                    self.final_answer = Some(text.to_string());
                }
                if record["permission_denials"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
                {
                    self.has_denied_actions = true;
                }
            }
            Backend::Agy if record["event"].as_str() == Some("result") => {
                let result = &record["result"];
                if let Some(text) = result["response"].as_str() {
                    self.final_answer = Some(text.to_string());
                }
                if result["denied_actions"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
                {
                    self.has_denied_actions = true;
                }
            }
            Backend::Opencode if record["type"].as_str() == Some("step_start") => {
                let message = record["part"]["messageID"].as_str().map(str::to_string);
                if message != self.opencode_message {
                    self.opencode_message = message;
                    self.final_answer = Some(String::new());
                }
            }
            Backend::Opencode if record["type"].as_str() == Some("text") => {
                let part = &record["part"];
                let message = part["messageID"].as_str().map(str::to_string);
                if message != self.opencode_message || self.final_answer.is_none() {
                    self.opencode_message = message;
                    self.final_answer = Some(String::new());
                }
                if let (Some(answer), Some(text)) = (&mut self.final_answer, part["text"].as_str())
                {
                    answer.push_str(text);
                }
            }
            Backend::Codex
                if record["type"].as_str() == Some("item.completed")
                    && record["item"]["type"].as_str() == Some("agent_message") =>
            {
                if let Some(text) = record["item"]["text"].as_str() {
                    self.final_answer = Some(text.to_string());
                }
            }
            _ => {}
        }
    }
}

fn session_id(model: Backend, record: &Value) -> Option<String> {
    let key = match model {
        Backend::Claude => "session_id",
        Backend::Codex => "thread_id",
        Backend::Agy => "conversation_id",
        Backend::Opencode => "sessionID",
        Backend::Ollama => return None,
    };
    record[key]
        .as_str()
        .filter(|id| !id.starts_with('-') && validate_model_name(id).is_ok())
        .map(str::to_string)
}

fn is_quota_event(model: Backend, record: &Value) -> bool {
    match model {
        Backend::Claude => match record["type"].as_str() {
            Some("rate_limit_event") => {
                let info = &record["rate_limit_info"];
                info["status"].as_str() == Some("rejected")
                    && info["isUsingOverage"].as_bool() != Some(true)
            }
            Some("error") => QUOTA_MESSAGE.is_match(record.to_string().as_bytes()),
            Some("result") if record["is_error"].as_bool() == Some(true) => {
                record["api_error_status"].as_u64() == Some(429)
                    || QUOTA_MESSAGE.is_match(record["result"].as_str().unwrap_or("").as_bytes())
            }
            _ => false,
        },
        Backend::Codex => match record["type"].as_str() {
            Some("error") => QUOTA_MESSAGE.is_match(record.to_string().as_bytes()),
            Some("turn.failed") => QUOTA_MESSAGE.is_match(record["error"].to_string().as_bytes()),
            _ => false,
        },
        Backend::Agy => match record["event"].as_str() {
            Some("error") => QUOTA_MESSAGE.is_match(record.to_string().as_bytes()),
            Some("result")
                if record["result"]["status"]
                    .as_str()
                    .is_some_and(|s| s != "SUCCESS") =>
            {
                ["status", "error", "message"].iter().any(|key| {
                    QUOTA_MESSAGE.is_match(record["result"][*key].to_string().as_bytes())
                })
            }
            _ => false,
        },
        Backend::Ollama => false,
        Backend::Opencode => {
            record["type"].as_str() == Some("error")
                && QUOTA_MESSAGE.is_match(record.to_string().as_bytes())
        }
    }
}

fn classify_completion(final_answer: Option<&str>, has_denied_actions: bool) -> Option<String> {
    let answer = final_answer.unwrap_or("").trim();
    if answer.is_empty() {
        return Some("Backend produced an empty final answer".into());
    }
    let decoration = |c: char| c.is_whitespace() || matches!(c, '`' | '*' | '_');
    let marker = answer
        .lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let rest = line
                .trim_start_matches(decoration)
                .strip_prefix("SANTARO_STATUS:")?;
            Some((index, rest.trim_matches(decoration)))
        })
        .last();
    if let Some((index, status)) = marker {
        if let Some(rest) = status.strip_prefix("INCOMPLETE") {
            let rest =
                rest.trim_start_matches(|c| decoration(c) || matches!(c, ':' | '.' | '-' | '—'));
            let trailing = answer
                .lines()
                .skip(index + 1)
                .collect::<Vec<_>>()
                .join("\n");
            let mut details = format!("{rest}\n{}", trailing.trim()).trim().to_string();
            if details.is_empty() {
                return Some("Backend reported SANTARO_STATUS: INCOMPLETE".into());
            }
            details.truncate(details.floor_char_boundary(MAX_REASON));
            return Some(details);
        }
        if status.trim_end_matches(|c| decoration(c) || c == '.') == "COMPLETE" {
            return None;
        }
    }
    Some(
        if has_denied_actions {
            "Backend reported denied actions without SANTARO_STATUS: COMPLETE"
        } else {
            "Backend did not confirm completion with SANTARO_STATUS: COMPLETE"
        }
        .into(),
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn model_name_becomes_a_cli_flag() {
        let mut codex = vec!["exec".to_string(), "--json".into(), "prompt".into()];
        super::model_args(Backend::Codex, "gpt-6.2-sol", &mut codex);
        assert_eq!(codex, ["exec", "-m", "gpt-6.2-sol", "--json", "prompt"]);
        let mut claude = vec!["-p".to_string()];
        super::model_args(Backend::Claude, "opus", &mut claude);
        assert_eq!(claude, ["-p", "--model", "opus"]);
        let mut agy = vec!["x".to_string()];
        super::model_args(Backend::Agy, "m", &mut agy);
        assert_eq!(agy, ["x"]);
        assert!(super::validate_model_name("a.b_c:d/e-1").is_ok());
        assert!(super::validate_model_name("bad name").is_err());
        assert!(super::validate_model_name(&"a".repeat(129)).is_err());
    }

    #[test]
    fn an_opencode_run_whose_last_step_says_nothing_is_incomplete() {
        let mut inspector = StdoutInspector::default();
        let stream = concat!(
            r#"{"type":"step_start","part":{"messageID":"m1"}}"#,
            "\n",
            r#"{"type":"text","part":{"messageID":"m1","text":"I'll help you implement it."}}"#,
            "\n",
            r#"{"type":"tool_use","part":{"messageID":"m1","tool":"read"}}"#,
            "\n",
            r#"{"type":"step_start","part":{"messageID":"m2"}}"#,
            "\n",
            r#"{"type":"step_finish","part":{"messageID":"m2","reason":"stop"}}"#,
            "\n",
        );
        assert!(!inspector.push(Backend::Opencode, stream.as_bytes()));
        assert_eq!(inspector.final_answer.as_deref(), Some(""));
        assert_eq!(
            classify_completion(inspector.final_answer.as_deref(), false).as_deref(),
            Some("Backend produced an empty final answer")
        );
    }

    #[test]
    fn opencode_runs_pin_their_main_and_small_model() {
        let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
        let pinned: serde_json::Value = serde_json::from_str(
            &super::opencode_pin(&args(&[
                "run", "-m", "ollama/a", "--model", "ollama/b", "p",
            ]))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            pinned,
            serde_json::json!({"model": "ollama/b", "small_model": "ollama/b"})
        );
        assert_eq!(super::opencode_pin(&args(&["run", "p"])), None);
    }

    #[test]
    fn opencode_answer_is_the_last_messages_text() {
        let mut inspector = StdoutInspector::default();
        let stream = concat!(
            r#"{"type":"text","part":{"messageID":"m1","text":"Looking at the file."}}"#,
            "\n",
            r#"{"type":"step_finish","part":{"tokens":{"input":10,"output":2}}}"#,
            "\n",
            r#"{"type":"text","part":{"messageID":"m2","text":"Done.\n"}}"#,
            "\n",
            r#"{"type":"text","part":{"messageID":"m2","text":"SANTARO_STATUS: COMPLETE"}}"#,
            "\n",
        );
        assert!(!inspector.push(Backend::Opencode, stream.as_bytes()));
        assert_eq!(
            inspector.final_answer.as_deref(),
            Some("Done.\nSANTARO_STATUS: COMPLETE")
        );
        assert_eq!(
            classify_completion(inspector.final_answer.as_deref(), false),
            None
        );
        assert!(is_quota_event(
            Backend::Opencode,
            &serde_json::json!({"type":"error","error":{"message":"429 rate limit"}})
        ));
    }

    use super::*;

    #[test]
    fn ignores_quota_strings_in_tool_results_and_allowed_rate_limit_events() {
        let mut claude = StdoutInspector::default();
        let allowed = br#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}
{"type":"assistant","message":{"content":[{"type":"text","text":"429 rate limit exceeded quota exceeded"}]}}
{"type":"user","message":{"content":[{"type":"tool_result","content":"usage limit resource_exhausted"}]}}
"#;
        assert!(!claude.push(Backend::Claude, allowed));

        let mut codex = StdoutInspector::default();
        let codex_file_read = br#"{"type":"item.completed","item":{"type":"command_execution","aggregated_output":"rate_limit_event quota exceeded 429"}}
{"type":"item.completed","item":{"type":"agent_message","text":"Found quota exceeded in runner.rs\nSANTARO_STATUS: COMPLETE"}}
"#;
        assert!(!codex.push(Backend::Codex, codex_file_read));
    }

    #[test]
    fn detects_real_quota_events() {
        let mut claude = StdoutInspector::default();
        assert!(claude.push(
            Backend::Claude,
            br#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected"}}
"#,
        ));

        let mut codex = StdoutInspector::default();
        assert!(codex.push(
            Backend::Codex,
            br#"{"type":"turn.failed","error":{"message":"usage limit reached"}}
"#,
        ));
    }

    fn is_quota(model: Backend, record: serde_json::Value) -> bool {
        StdoutInspector::default().push(model, format!("{record}\n").as_bytes())
    }

    #[test]
    fn only_error_fields_of_real_events_report_quota() {
        use serde_json::json;
        let words = "429 rate-limit usage limit quota exceeded resource_exhausted";
        assert!(!is_quota(
            Backend::Agy,
            json!({"event": "step_update", "step_update": {"step_type": "agent_response", "text_delta": words}}),
        ));
        assert!(!is_quota(
            Backend::Agy,
            json!({"event": "result", "result": {"status": "ERROR", "response": words, "usage": {"total_tokens": 429}}}),
        ));
        assert!(is_quota(
            Backend::Agy,
            json!({"event": "result", "result": {"status": "ERROR", "error": "RESOURCE_EXHAUSTED"}}),
        ));
        for info in [
            json!({"status": "allowed_warning"}),
            json!({"status": "rejected", "isUsingOverage": true}),
        ] {
            assert!(!is_quota(
                Backend::Claude,
                json!({"type": "rate_limit_event", "rate_limit_info": info}),
            ));
        }
        assert!(is_quota(
            Backend::Claude,
            json!({"type": "result", "is_error": true, "api_error_status": 429, "result": "You've hit your limit"}),
        ));
        assert!(!is_quota(
            Backend::Claude,
            json!({"type": "result", "is_error": false, "result": words}),
        ));
    }

    #[test]
    fn reads_the_last_status_marker_through_markdown() {
        let verdict = |answer| classify_completion(Some(answer), true);
        assert_eq!(verdict("Done.\n`SANTARO_STATUS: COMPLETE`"), None);
        assert_eq!(verdict("**SANTARO_STATUS:** COMPLETE."), None);
        assert_eq!(
            verdict("SANTARO_STATUS: INCOMPLETE is one marker.\nSANTARO_STATUS: COMPLETE"),
            None
        );
        assert_eq!(
            verdict("**SANTARO_STATUS: INCOMPLETE** - tests not run").as_deref(),
            Some("tests not run")
        );
        let long = format!("SANTARO_STATUS: INCOMPLETE {}", "é".repeat(MAX_REASON));
        assert!(classify_completion(Some(&long), false).unwrap().len() <= MAX_REASON);
        assert!(classify_completion(None, false).is_some());
        assert!(classify_completion(Some("Answer only."), false).is_some());
    }

    #[test]
    fn classifies_incomplete_and_complete_outputs() {
        let mut agy = StdoutInspector::default();
        agy.push(
            Backend::Agy,
            br#"{"event":"result","result":{"status":"SUCCESS","response":"","denied_actions":["write_file"]}}
"#,
        );
        assert!(classify_completion(agy.final_answer.as_deref(), agy.has_denied_actions).is_some());

        let mut claude_denied = StdoutInspector::default();
        claude_denied.push(
            Backend::Claude,
            br#"{"type":"result","result":"Tried to edit.","permission_denials":[{"tool":"Edit"}]}
"#,
        );
        assert!(
            classify_completion(
                claude_denied.final_answer.as_deref(),
                claude_denied.has_denied_actions
            )
            .is_some()
        );

        let mut codex_incomplete = StdoutInspector::default();
        codex_incomplete.push(
            Backend::Codex,
            br#"{"type":"item.completed","item":{"type":"agent_message","text":"Edited files.\nSANTARO_STATUS: INCOMPLETE\ntests could not run"}}
"#,
        );
        assert_eq!(
            classify_completion(
                codex_incomplete.final_answer.as_deref(),
                codex_incomplete.has_denied_actions
            )
            .as_deref(),
            Some("tests could not run")
        );

        let mut claude_complete = StdoutInspector::default();
        claude_complete.push(
            Backend::Claude,
            br#"{"type":"result","result":"All done.\nSANTARO_STATUS: COMPLETE","permission_denials":[{"tool":"Bash"}]}
"#,
        );
        assert_eq!(
            classify_completion(
                claude_complete.final_answer.as_deref(),
                claude_complete.has_denied_actions
            ),
            None
        );
    }
}
