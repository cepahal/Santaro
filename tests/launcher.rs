//! The `santaro` launcher swaps in new router builds without dropping the host's connection.

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(30);

struct Host {
    child: Child,
    input: ChildStdin,
    output: Receiver<Value>,
    next_id: u64,
    notifications: Vec<Value>,
}

impl Host {
    fn start(dir: &Path, worker: &Path, config: &Path) -> Result<Self> {
        let closed = std::net::TcpListener::bind("127.0.0.1:0")?
            .local_addr()?
            .port();
        let mut child = Command::new(env!("CARGO_BIN_EXE_santaro"))
            .env("SANTARO_WORKER", worker)
            .env("SANTARO_CONFIG", config)
            .env("CODEX_HOME", dir)
            .env("USERPROFILE", dir)
            .env("HOME", dir)
            .env("LOCALAPPDATA", dir)
            .env("ProgramFiles", dir)
            .env("npm_config_prefix", dir)
            .env("PATH", dir)
            .env("AGENTLINK_HOME", dir)
            .env("BATON_AUTOSTART", "0")
            .env("BATON_PORT", closed.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdout = child.stdout.take().context("stdout")?;
        let (send, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    panic!("launcher wrote a non-JSON line: {line}");
                };
                if send.send(value).is_err() {
                    break;
                }
            }
        });
        let input = child.stdin.take().context("stdin")?;
        Ok(Self {
            child,
            input,
            output,
            next_id: 0,
            notifications: Vec::new(),
        })
    }

    fn send(&mut self, message: Value) -> Result<()> {
        writeln!(self.input, "{message}")?;
        self.input.flush()?;
        Ok(())
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let deadline = Instant::now() + WAIT;
        loop {
            let message = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .with_context(|| format!("no reply to {method}"))?;
            if message["id"] == id {
                ensure!(message.get("error").is_none(), "{method}: {message}");
                return Ok(message["result"].clone());
            }
            self.notifications.push(message);
        }
    }

    /// Waits for a notification matching `wanted`, keeping the others.
    fn wait_for(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Result<Value> {
        if let Some(found) = self.notifications.iter().find(|n| wanted(n)) {
            return Ok(found.clone());
        }
        let deadline = Instant::now() + WAIT;
        loop {
            let message = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .with_context(|| format!("never saw {what}; got {:?}", self.notifications))?;
            if wanted(&message) {
                return Ok(message);
            }
            self.notifications.push(message);
        }
    }

    fn tool_names(&mut self) -> Result<Vec<String>> {
        let tools = self.call("tools/list", json!({}))?;
        Ok(tools["tools"]
            .as_array()
            .context("tools array")?
            .iter()
            .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
            .collect())
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn config(dir: &Path) -> Result<std::path::PathBuf> {
    let gone = if cfg!(windows) {
        "C:\\santaro-test-gone\\cli.exe"
    } else {
        "/santaro-test-gone/cli"
    };
    let gone = toml::Value::String(gone.into());
    let state = toml::Value::String(dir.join("state").to_string_lossy().into_owned());
    let mut text = format!("state_dir = {state}\n[classifier]\nenabled = false\n");
    for model in ["codex", "agy", "claude"] {
        text.push_str(&format!(
            "[backends.{model}]\nbinary = {gone}\nargs = []\nstdin_prompt = true\nfive_hour_capacity = 100\nweekly_capacity = 500\n"
        ));
    }
    let path = dir.join("config.toml");
    fs::write(&path, text)?;
    Ok(path)
}

/// Simulate deployment by replacing a directory entry, never editing a running image.
fn replace_build(worker: &Path, broken: bool) -> Result<()> {
    thread::sleep(Duration::from_millis(1100));
    let retired = worker.with_extension(if broken { "previous" } else { "initial" });
    fs::rename(worker, retired)?;
    if broken {
        fs::write(worker, b"not a program")?;
    } else {
        fs::copy(env!("CARGO_BIN_EXE_santaro-router"), worker)?;
        // CopyFile on Windows preserves the previous build's timestamp.
        fs::OpenOptions::new()
            .write(true)
            .open(worker)?
            .set_modified(std::time::SystemTime::now())?;
    }
    Ok(())
}

#[test]
fn swaps_in_new_builds_and_keeps_serving_when_one_is_broken() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let name = if cfg!(windows) {
        "santaro-router.exe"
    } else {
        "santaro-router"
    };
    let worker = dir.path().join(name);
    fs::copy(env!("CARGO_BIN_EXE_santaro-router"), &worker)?;
    let config = config(dir.path())?;
    let mut host = Host::start(dir.path(), &worker, &config)?;

    let init = host.call(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "launcher-test", "version": "1"},
        }),
    )?;
    assert_eq!(init["serverInfo"]["name"], "santaro-router");
    assert_eq!(init["capabilities"]["tools"]["listChanged"], true, "{init}");
    host.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
    assert!(host.tool_names()?.contains(&"route_task".to_owned()));

    // An update replaces the worker between requests.
    replace_build(&worker, false)?;
    host.wait_for("tools/list_changed", |n| {
        n["method"] == "notifications/tools/list_changed"
    })?;
    // The new router got the replayed handshake and answers on the same connection.
    assert!(host.tool_names()?.contains(&"list_models".to_owned()));

    // A build that cannot start is reported and the running router keeps serving.
    replace_build(&worker, true)?;
    let error = host.wait_for("an error log message", |n| {
        n["method"] == "notifications/message" && n["params"]["level"] == "error"
    })?;
    let text = error["params"]["data"].as_str().unwrap_or_default();
    assert!(text.contains("previous build keeps running"), "{text}");
    assert!(host.tool_names()?.contains(&"route_task".to_owned()));
    Ok(())
}

#[test]
fn a_host_launching_the_router_directly_gets_the_launcher_and_reload_notifications() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let router = dir.path().join(format!("santaro-router{ext}"));
    fs::copy(env!("CARGO_BIN_EXE_santaro-router"), &router)?;
    fs::copy(
        env!("CARGO_BIN_EXE_santaro"),
        dir.path().join(format!("santaro{ext}")),
    )?;
    let config = config(dir.path())?;
    // What a host config that names santaro-router does.
    let closed = std::net::TcpListener::bind("127.0.0.1:0")?
        .local_addr()?
        .port();
    let mut child = Command::new(&router)
        .env("SANTARO_CONFIG", &config)
        .env("CODEX_HOME", dir.path())
        .env("USERPROFILE", dir.path())
        .env("HOME", dir.path())
        .env("LOCALAPPDATA", dir.path())
        .env("ProgramFiles", dir.path())
        .env("npm_config_prefix", dir.path())
        .env("PATH", dir.path())
        .env("AGENTLINK_HOME", dir.path())
        .env("BATON_AUTOSTART", "0")
        .env("BATON_PORT", closed.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;
    let stdout = child.stdout.take().context("stdout")?;
    let (send, output) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(value) = serde_json::from_str::<Value>(&line)
                && send.send(value).is_err()
            {
                break;
            }
        }
    });
    let mut host = Host {
        input: child.stdin.take().context("stdin")?,
        child,
        output,
        next_id: 0,
        notifications: Vec::new(),
    };
    let init = host.call(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "launcher-test", "version": "1"},
        }),
    )?;
    // Only the launcher adds listChanged.
    assert_eq!(init["capabilities"]["tools"]["listChanged"], true, "{init}");
    host.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
    // The launcher also tracks replacements for direct router clients.
    replace_build(&router, false)?;
    host.wait_for("tools/list_changed", |n| {
        n["method"] == "notifications/tools/list_changed"
    })?;
    assert!(host.tool_names()?.contains(&"route_task".to_owned()));
    Ok(())
}
