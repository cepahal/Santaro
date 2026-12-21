//! Runs a sandboxed worker's subtasks outside its sandbox.
//!
//! Codex's Windows sandbox stops every process its shell starts from launching programs of its
//! own, so a local model started from inside it cannot run a shell, search files or run tests.
//! While a Codex worker runs, its router listens on a loopback port with a random token, and
//! `santaro-router delegate` in the worker's shell sends the subtask here instead of routing it
//! itself. The router then starts `delegate` again, unsandboxed, in the worker's own directory.

use crate::config::Backend;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;

pub const URL_VAR: &str = "SANTARO_RELAY_URL";
pub const TOKEN_VAR: &str = "SANTARO_RELAY_TOKEN";
const TOKEN_HEADER: &str = "x-santaro-relay";
const MAX_REQUEST: usize = 1024 * 1024;

/// One subtask, as `santaro-router delegate` was asked for it. The working directory is not
/// part of it: the relay only runs subtasks in the directory of the worker it serves.
#[derive(Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Subtask {
    pub prompt: String,
    #[serde(default)]
    pub model: Option<Backend>,
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(default)]
    pub reads: Vec<String>,
    #[serde(default)]
    pub intents: Vec<String>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub title: Option<String>,
}

/// A running relay; it stops when dropped.
pub struct Relay {
    pub url: String,
    pub token: String,
    stop: CancellationToken,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Relay {
    /// Listens on 127.0.0.1. Each subtask runs `exe delegate` in `dir`, on the local model,
    /// with `env` added: the worker's identity, so the subtask links to it in Baton and may
    /// use the files it claimed.
    pub async fn start(
        exe: PathBuf,
        dir: PathBuf,
        env: Vec<(String, String)>,
        check: Option<ParentCheck>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}/delegate", listener.local_addr()?);
        let token = uuid::Uuid::new_v4().simple().to_string();
        let stop = CancellationToken::new();
        let serving = Serving {
            exe,
            dir,
            env,
            token: token.clone(),
            check,
        };
        let cancelled = stop.clone();
        tokio::spawn(async move {
            let serving = std::sync::Arc::new(serving);
            loop {
                let socket = tokio::select! {
                    () = cancelled.cancelled() => return,
                    accepted = listener.accept() => match accepted {
                        Ok((socket, _)) => socket,
                        Err(error) => {
                            tracing::warn!(%error, "Relay could not accept a connection");
                            continue;
                        }
                    },
                };
                let serving = serving.clone();
                let cancelled = cancelled.clone();
                tokio::spawn(async move {
                    tokio::select! {
                        () = cancelled.cancelled() => {}
                        result = serving.answer(socket) => {
                            if let Err(error) = result {
                                tracing::warn!(%error, "Relay request failed");
                            }
                        }
                    }
                });
            }
        });
        Ok(Self { url, token, stop })
    }

    /// The variables that point `santaro-router delegate` at this relay.
    pub fn env(&self) -> [(String, String); 2] {
        [
            (URL_VAR.into(), self.url.clone()),
            (TOKEN_VAR.into(), self.token.clone()),
        ]
    }
}

/// Only the outer request supplies verification. Never accept a command over HTTP.
pub struct ParentCheck {
    pub files: Vec<String>,
    pub reads: Vec<String>,
    pub command: String,
}

impl ParentCheck {
    fn applies(&self, task: &Subtask) -> bool {
        !task.read_only
            && !self.files.is_empty()
            && self.files == task.files
            && self.reads == task.reads
    }
}

struct Serving {
    check: Option<ParentCheck>,
    exe: PathBuf,
    dir: PathBuf,
    env: Vec<(String, String)>,
    token: String,
}

impl Serving {
    async fn answer(&self, mut socket: TcpStream) -> Result<()> {
        let (status, body) = match self.handle(&mut socket).await {
            Ok(body) => ("200 OK", body),
            Err(error) => ("500 Internal Server Error", format!("{error:#}")),
        };
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(response.as_bytes()).await?;
        socket.shutdown().await?;
        Ok(())
    }

    async fn handle(&self, socket: &mut TcpStream) -> Result<String> {
        let (head, body) = read_request(socket).await?;
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default();
        if request_line.split_whitespace().take(2).collect::<Vec<_>>() != ["POST", "/delegate"] {
            bail!("the relay only accepts POST /delegate");
        }
        let authorized = lines.any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.trim().eq_ignore_ascii_case(TOKEN_HEADER) && value.trim() == self.token
            })
        });
        if !authorized {
            bail!("wrong or missing relay token");
        }
        let subtask: Subtask =
            serde_json::from_slice(&body).context("the relay request is not a subtask")?;
        if subtask.model.is_some_and(|model| !model.is_local()) {
            bail!("the relay accepts only local models");
        }
        if subtask.model_name.is_some() && subtask.model.is_none() {
            bail!("model_name needs a local model");
        }
        if subtask.prompt.trim().is_empty() || subtask.prompt.contains('\0') {
            bail!("the subtask prompt is empty");
        }
        self.run(&subtask).await
    }

    async fn run(&self, subtask: &Subtask) -> Result<String> {
        let prompt_file = std::env::temp_dir().join(format!(
            "santaro-relay-{}.txt",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&prompt_file, &subtask.prompt)?;
        let mut args = delegate_args(&self.dir, &prompt_file, subtask);
        if let Some(check) = self.check.as_ref().filter(|check| check.applies(subtask)) {
            args.extend(["--verify".to_owned(), check.command.clone()]);
        }
        let output = tokio::process::Command::new(&self.exe)
            .args(args)
            .envs(self.env.iter().map(|(key, value)| (key, value)))
            // The child routes the subtask itself; it must not find this relay again.
            .env("SANTARO_RELAY_CHILD", "1")
            .env_remove(URL_VAR)
            .env_remove(TOKEN_VAR)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await;
        let _ = std::fs::remove_file(&prompt_file);
        let output = output.with_context(|| format!("starting {}", self.exe.display()))?;
        if !output.status.success() {
            bail!(
                "delegate exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

/// The `delegate` command line for a relayed subtask: the selected local model, in `dir`.
fn delegate_args(dir: &Path, prompt_file: &Path, subtask: &Subtask) -> Vec<String> {
    let mut args = vec![
        "delegate".to_string(),
        "--dir".into(),
        dir.display().to_string(),
        "--prompt-file".into(),
        prompt_file.display().to_string(),
        "--model".into(),
        subtask.model.unwrap_or(Backend::Ollama).name().into(),
    ];
    if let Some(model_name) = &subtask.model_name {
        args.push("--model-name".into());
        args.push(model_name.clone());
    }
    for (flag, list) in [
        ("--files", &subtask.files),
        ("--reads", &subtask.reads),
        ("--intents", &subtask.intents),
    ] {
        if !list.is_empty() {
            args.push(flag.into());
            args.push(list.join(","));
        }
    }
    if subtask.read_only {
        args.push("--read-only".into());
    }
    if let Some(title) = &subtask.title {
        args.push("--title".into());
        args.push(title.clone());
    }
    args
}

async fn read_request(socket: &mut TcpStream) -> Result<(String, Vec<u8>)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break at;
        }
        if buffer.len() > MAX_REQUEST {
            bail!("relay request too large");
        }
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            bail!("relay request ended early");
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let length = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    if length > MAX_REQUEST {
        bail!("relay request too large");
    }
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        let read = socket.read(&mut chunk).await?;
        if read == 0 {
            bail!("relay request body ended early");
        }
        body.extend_from_slice(&chunk[..read]);
    }
    body.truncate(length);
    Ok((head, body))
}

/// The worker side: sends a subtask to the relay named in the environment, if there is one.
/// Returns `None` outside a relayed worker, so `delegate` routes the subtask itself.
pub async fn forward(subtask: &Subtask) -> Option<Result<String>> {
    let url = std::env::var(URL_VAR).ok()?;
    let token = std::env::var(TOKEN_VAR).unwrap_or_default();
    Some(
        async {
            let response = reqwest::Client::builder()
                .no_proxy()
                .build()?
                .post(&url)
                .header(TOKEN_HEADER, token)
                .json(subtask)
                .send()
                .await
                .with_context(|| format!("reaching Santaro's relay at {url}"))?;
            let status = response.status();
            let body = response.text().await?;
            if !status.is_success() {
                bail!("Santaro's relay refused the subtask: {body}");
            }
            Ok(body)
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_identical_edit_inherits_parent_verification() {
        let check = ParentCheck {
            files: vec!["src".into()],
            reads: vec!["tests".into()],
            command: "cargo test".into(),
        };
        let mut request = Subtask {
            files: check.files.clone(),
            reads: check.reads.clone(),
            ..Default::default()
        };
        assert!(check.applies(&request));
        request.read_only = true;
        assert!(!check.applies(&request));
        request.read_only = false;
        request.reads.clear();
        assert!(!check.applies(&request));
        request.reads = check.reads.clone();
        request.files.push("extra".into());
        assert!(!check.applies(&request));
    }

    #[test]
    fn relayed_subtasks_use_the_selected_local_model_in_the_workers_directory() {
        let subtask = Subtask {
            prompt: "x".into(),
            model: Some(Backend::Ollama),
            model_name: Some("huihui_ai/qwen3.5-abliterated:4b".into()),
            files: vec!["a.py".into(), "b.py".into()],
            read_only: true,
            title: Some("tests".into()),
            ..Default::default()
        };
        let args = delegate_args(Path::new("/work"), Path::new("/tmp/p.txt"), &subtask);
        let joined = args.join(" ");
        assert!(joined.contains("--dir /work"), "{joined}");
        assert!(joined.contains("--model ollama"), "{joined}");
        assert!(
            joined.contains("--model-name huihui_ai/qwen3.5-abliterated:4b"),
            "{joined}"
        );
        assert!(joined.contains("--files a.py,b.py"), "{joined}");
        assert!(joined.contains("--read-only"), "{joined}");
        assert!(joined.contains("--title tests"), "{joined}");
        assert!(!joined.contains("--reads"), "{joined}");
    }

    #[tokio::test]
    async fn refuses_requests_without_the_token() {
        let relay = Relay::start("missing-exe".into(), ".".into(), Vec::new(), None)
            .await
            .unwrap();
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(&relay.url)
            .header(TOKEN_HEADER, "wrong")
            .json(&Subtask {
                prompt: "x".into(),
                ..Default::default()
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 500);
        assert!(response.text().await.unwrap().contains("token"));
    }

    #[tokio::test]
    async fn runs_an_authorized_subtask_and_reports_a_failed_one() {
        // A missing executable: the request is accepted and the launch failure comes back.
        let relay = Relay::start(
            "santaro-relay-missing-exe".into(),
            ".".into(),
            Vec::new(),
            None,
        )
        .await
        .unwrap();
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(&relay.url)
            .header(TOKEN_HEADER, &relay.token)
            .json(&Subtask {
                prompt: "x".into(),
                ..Default::default()
            })
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 500);
        assert!(
            response
                .text()
                .await
                .unwrap()
                .contains("santaro-relay-missing-exe")
        );
    }
}
