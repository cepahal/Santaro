use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(15);

struct Session {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<String>,
    next_id: u64,
    notifications: Vec<Value>,
}

impl Session {
    fn start(config: &Path) -> Result<Self> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_santaro-router"))
            .env("LLM_ROUTER_CONFIG", config)
            // Keep this machine's Codex rate-limit readings out of the tests.
            .env("CODEX_HOME", config.parent().unwrap_or(config))
            // Keep the test router out of this machine's agentlink registry and Baton.
            .env("AGENTLINK_HOME", config.parent().unwrap_or(config))
            .env("BATON_AUTOSTART", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdout = child.stdout.take().context("stdout")?;
        let (send, output) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if send.send(line).is_err() {
                    break;
                }
            }
        });
        let input = child.stdin.take().context("stdin")?;
        let mut session = Self {
            child,
            input: Some(input),
            output,
            next_id: 0,
            notifications: Vec::new(),
        };
        let initialized = session.call(
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": {"name": "router-test", "version": "1"},
            }),
        )?;
        assert_eq!(initialized["serverInfo"]["name"], "santaro-router");
        assert_eq!(initialized["serverInfo"]["title"], "Santaro Router");
        session.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        Ok(session)
    }

    fn send(&mut self, message: Value) -> Result<()> {
        let input = self.input.as_mut().context("stdio closed")?;
        writeln!(input, "{message}")?;
        input.flush()?;
        Ok(())
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let deadline = Instant::now() + WAIT;
        loop {
            let line = self
                .output
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))?;
            let message: Value =
                serde_json::from_str(&line).with_context(|| format!("Non-MCP stdout: {line}"))?;
            if message["id"] == id {
                ensure!(
                    message.get("error").is_none(),
                    "MCP request {method}: {message}"
                );
                return Ok(message["result"].clone());
            }
            self.notifications.push(message);
        }
    }

    fn tool(&mut self, name: &str, args: Value) -> Result<Value> {
        let response = self.call("tools/call", json!({"name": name, "arguments": args}))?;
        ensure!(
            response.get("structuredContent").is_some(),
            "{name}: {response}"
        );
        Ok(response["structuredContent"].clone())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Copy)]
enum Fixture {
    Fail,
    Quota,
    Long,
    Success,
    /// Exits 0 and reports unfinished work.
    Incomplete,
    /// Exits 0 with an empty answer and a denied action, as headless agy does.
    Denied,
    /// Succeeds after quoting quota messages from a file it read.
    QuotaText,
    /// Fails after quoting quota messages from a file it read.
    QuotaTextFail,
}

/// One final answer in each backend's event format.
fn answer(text: &str) -> Vec<Value> {
    vec![
        json!({"type": "item.completed", "item": {"type": "agent_message", "text": text}}),
        json!({"type": "result", "result": text}),
        json!({"event": "result", "result": {"status": "SUCCESS", "response": text}}),
    ]
}

/// Quota wording in the places a CLI echoes files and its own prose.
fn quoted_quota() -> Vec<Value> {
    let text = "HTTP 429 rate limit exceeded, usage limit, quota exceeded, resource_exhausted";
    vec![
        json!({"type": "item.completed", "item": {"type": "command_execution", "aggregated_output": text}}),
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "content": text}]}}),
        json!({"event": "step_update", "step_update": {"step_type": "agent_response", "text_delta": text}}),
    ]
}

fn events(fixture: Fixture) -> Vec<Value> {
    let success = || answer("successful result\nSANTARO_STATUS: COMPLETE");
    match fixture {
        Fixture::Success => success(),
        Fixture::Incomplete => answer("SANTARO_STATUS: INCOMPLETE tests could not run"),
        Fixture::Denied => vec![json!({"event": "result", "result": {
            "status": "SUCCESS", "response": "",
            "denied_actions": [{"action": "command", "display_name": "Bash"}],
        }})],
        Fixture::QuotaText => [quoted_quota(), success()].concat(),
        Fixture::QuotaTextFail => quoted_quota(),
        Fixture::Fail | Fixture::Quota | Fixture::Long => Vec::new(),
    }
}

#[cfg(windows)]
fn command(fixture: Fixture) -> (String, Vec<String>) {
    let shell = Path::new(&std::env::var("SystemRoot").unwrap())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let command = match fixture {
        Fixture::Fail => "[Console]::WriteLine('first checkpoint'); exit 23",
        Fixture::Quota => "[Console]::Error.WriteLine('HTTP 429 quota exceeded'); exit 29",
        Fixture::Long => "[Console]::WriteLine('durable checkpoint'); Start-Sleep -Seconds 8",
        _ => "",
    };
    let mut command = command.to_owned();
    if command.is_empty() {
        for event in events(fixture) {
            command.push_str(&format!("[Console]::WriteLine('{event}'); "));
        }
        let code = i32::from(matches!(fixture, Fixture::QuotaTextFail));
        command.push_str(&format!("exit {code}"));
    }
    let args = [
        "-NoLogo",
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        &command,
    ];
    (
        shell.to_string_lossy().into_owned(),
        args.into_iter().map(str::to_owned).collect(),
    )
}

#[cfg(unix)]
fn command(fixture: Fixture) -> (String, Vec<String>) {
    let command = match fixture {
        Fixture::Fail => "printf 'first checkpoint\\n'; exit 23",
        Fixture::Quota => "printf 'HTTP 429 quota exceeded\\n' >&2; exit 29",
        Fixture::Long => "printf 'durable checkpoint\\n'; sleep 8",
        _ => "",
    };
    let mut command = command.to_owned();
    if command.is_empty() {
        for event in events(fixture) {
            command.push_str(&format!("printf '%s\\n' '{event}'; "));
        }
        let code = i32::from(matches!(fixture, Fixture::QuotaTextFail));
        command.push_str(&format!("exit {code}"));
    }
    ("/bin/sh".into(), vec!["-c".into(), command])
}

fn config(dir: &Path, fixtures: [Fixture; 3], timeout_seconds: u64) -> Result<std::path::PathBuf> {
    let path = dir.join("config.toml");
    let quoted_dir = toml::Value::String(dir.join("state").to_string_lossy().into_owned());
    let mut config = format!(
        "state_dir = {quoted_dir}\n[classifier]\nenabled = false\n[routing]\nworker_delegation = false\ncheckpoint_seconds = 1\ntimeout_seconds = {timeout_seconds}\n",
    );
    for (model, fixture) in ["codex", "agy", "claude"].into_iter().zip(fixtures) {
        let (binary, args) = command(fixture);
        let binary = toml::Value::String(binary);
        let args = toml::Value::Array(args.into_iter().map(toml::Value::String).collect());
        config.push_str(&format!(
            "[backends.{model}]\nbinary = {binary}\nargs = {args}\nstdin_prompt = true\nfive_hour_capacity = 100\nweekly_capacity = 500\n",
        ));
    }
    std::fs::write(&path, config)?;
    Ok(path)
}

fn args(dir: &Path) -> Value {
    json!({
        "prompt": "Implement a feature",
        "working_dir": dir,
        "preferred_model": "codex",
    })
}

#[test]
fn discovers_tools_and_prompt_and_enforces_weekly_gate() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let mut session = Session::start(&config)?;
    let tools = session.call("tools/list", json!({}))?;
    let names: Vec<_> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), 15);
    for tool in [
        "route_task",
        "run_local",
        "get_task_status",
        "wait_for_tasks",
        "cancel_task",
        "get_usage_report",
        "calibrate_usage",
        "toggle_router",
        "list_claims",
        "integrate_task",
        "open_baton",
        "baton_sync_state",
        "baton_publish_session",
        "baton_add_note",
        "baton_handoff_action",
    ] {
        assert!(names.contains(&tool));
    }
    let uri = "ui://santaro/baton";
    let launcher = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "open_baton")
        .unwrap();
    assert_eq!(launcher["_meta"]["ui"]["resourceUri"], uri);
    for tool in tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|entry| entry["name"].as_str().unwrap().starts_with("baton_"))
    {
        assert_eq!(tool["_meta"]["ui"]["visibility"], json!(["app"]));
    }
    let resources = session.call("resources/list", json!({}))?;
    assert_eq!(resources["resources"][0]["uri"], uri);
    let resource = session.call("resources/read", json!({ "uri": uri }))?;
    assert_eq!(
        resource["contents"][0]["mimeType"],
        "text/html;profile=mcp-app"
    );
    assert_eq!(
        resource["contents"][0]["_meta"]["ui"]["csp"]["connectDomains"],
        json!([])
    );
    assert_eq!(
        resource["contents"][0]["_meta"]["ui"]["preferredDisplayMode"],
        "fullscreen"
    );
    let open_prompt = session.call("prompts/get", json!({"name": "open_baton"}))?;
    assert!(
        open_prompt["messages"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("open_baton")
    );
    let prompts = session.call("prompts/list", json!({}))?;
    assert!(
        prompts["prompts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|prompt| prompt["name"] == "delegate_mode")
    );
    let prompt = session.call("prompts/get", json!({"name": "delegate_mode"}))?;
    let text = prompt["messages"][0]["content"]["text"].as_str().unwrap();
    assert!(text.contains("orchestrator"));
    assert!(text.contains("re-route the leftover work"));

    session.tool(
        "calibrate_usage",
        json!({"model": "codex", "weekly_pct": 75}),
    )?;
    let result = session.tool("route_task", args(dir.path()))?;
    assert_eq!(result["status"], "confirmation_required");
    assert_eq!(result["confirmation"]["code"], "CONFIRMATION_REQUIRED");
    assert_eq!(result["confirmation"]["weekly_pct"], 75.0);
    let report = session.tool("get_usage_report", json!({}))?;
    assert_eq!(report["models"][0]["attempts"], 0);
    let mut approved = args(dir.path());
    approved["force_override"] = true.into();
    let result = session.tool("route_task", approved)?;
    assert_eq!(result["status"], "completed");
    assert_eq!(result["attempts"][0]["model"], "codex");
    assert!(
        result["attempts"][0]["stdout"]
            .as_str()
            .unwrap()
            .contains("successful result")
    );
    Ok(())
}

#[test]
fn retries_failure_and_quota_error_then_spills_to_claude() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Fail, Fixture::Quota, Fixture::Success],
        10,
    )?;
    let mut session = Session::start(&config)?;
    let result = session.tool("route_task", args(dir.path()))?;
    assert_eq!(result["status"], "completed", "{result}");
    let attempts = result["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[0]["exit_code"], 23);
    assert!(
        attempts[0]["stdout"]
            .as_str()
            .unwrap()
            .contains("first checkpoint")
    );
    assert_eq!(attempts[1]["model"], "agy");
    assert_eq!(attempts[1]["exit_code"], 29);
    assert_eq!(attempts[1]["reason"], "CLI reported a rate or quota limit");
    assert_eq!(attempts[2]["model"], "claude");
    let report = session.tool("get_usage_report", json!({}))?;
    assert!(report["models"][1]["cooldown_until_unix"].is_number());
    Ok(())
}

#[test]
fn unfinished_work_fails_over_without_cooldown() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Incomplete, Fixture::Denied, Fixture::Success],
        10,
    )?;
    let mut session = Session::start(&config)?;
    let result = session.tool("route_task", args(dir.path()))?;
    assert_eq!(result["status"], "completed", "{result}");
    let attempts = result["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[0]["status"], "incomplete");
    assert_eq!(attempts[0]["exit_code"], 0);
    assert_eq!(attempts[0]["reason"], "tests could not run");
    assert_eq!(attempts[1]["status"], "incomplete");
    assert_eq!(attempts[2]["status"], "completed");
    let report = session.tool("get_usage_report", json!({}))?;
    for model in report["models"].as_array().unwrap() {
        assert!(model["cooldown_until_unix"].is_null(), "{model}");
    }
    Ok(())
}

#[test]
fn stays_incomplete_with_reasons_when_no_backend_finishes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    // The last attempt fails outright, which must not hide the unfinished work.
    let config = config(
        dir.path(),
        [Fixture::Incomplete, Fixture::Denied, Fixture::Fail],
        10,
    )?;
    let mut session = Session::start(&config)?;
    let result = session.tool("route_task", args(dir.path()))?;
    assert_eq!(result["status"], "incomplete", "{result}");
    assert_eq!(result["attempts"][2]["status"], "failed");
    let reason = result["reason"].as_str().unwrap();
    for part in [
        "codex: tests could not run",
        "agy: PERMISSION_DENIED",
        "Backend produced an empty final answer",
        "claude: CLI exited",
    ] {
        assert!(reason.contains(part), "{reason}");
    }
    Ok(())
}

#[test]
fn quota_words_in_tool_output_are_not_a_rate_limit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::QuotaTextFail, Fixture::QuotaText, Fixture::Success],
        10,
    )?;
    let mut session = Session::start(&config)?;
    let result = session.tool("route_task", args(dir.path()))?;
    assert_eq!(result["status"], "completed", "{result}");
    let attempts = result["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert!(
        attempts[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("CLI exited"),
        "{result}"
    );
    assert_eq!(attempts[1]["model"], "agy");
    assert_eq!(attempts[1]["status"], "completed");
    let report = session.tool("get_usage_report", json!({}))?;
    assert!(report["models"][1]["cooldown_until_unix"].is_null());
    Ok(())
}

#[test]
fn polls_partial_output_and_recovers_after_server_crash() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Long, Fixture::Success, Fixture::Success],
        20,
    )?;
    let mut session = Session::start(&config)?;
    let mut request = args(dir.path());
    request["async_mode"] = true.into();
    let response = session.tool("route_task", request)?;
    assert_eq!(response["status"], "accepted");
    let status_args = json!({"task_id": response["task_id"], "verbose": true});
    let deadline = Instant::now() + WAIT;
    loop {
        let status = session.tool("get_task_status", status_args.clone())?;
        assert_eq!(status["status"], "running", "{status}");
        if status["attempts"][0]["stdout"]
            .as_str()
            .unwrap()
            .contains("durable checkpoint")
        {
            break;
        }
        ensure!(Instant::now() < deadline, "Checkpoint was never persisted");
        thread::sleep(Duration::from_millis(100));
    }
    drop(session);
    let mut session = Session::start(&config)?;
    let restored = session.tool("get_task_status", status_args)?;
    assert_eq!(restored["status"], "failed");
    assert!(
        restored["attempts"][0]["stdout"]
            .as_str()
            .unwrap()
            .contains("durable checkpoint")
    );
    assert!(restored["reason"].as_str().unwrap().contains("restarted"));
    Ok(())
}

#[test]
fn persists_toggle_across_restart() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let mut session = Session::start(&config)?;
    assert_eq!(
        session.tool("toggle_router", json!({"enabled": false}))?["enabled"],
        false
    );
    drop(session);
    let mut session = Session::start(&config)?;
    assert_eq!(
        session.tool("get_usage_report", json!({}))?["enabled"],
        false
    );
    assert_eq!(
        session.tool("route_task", args(dir.path()))?["status"],
        "disabled"
    );
    assert_eq!(
        session.tool("toggle_router", json!({"enabled": true}))?["enabled"],
        true
    );
    Ok(())
}

#[test]
fn balances_general_work_by_the_busier_window() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let mut session = Session::start(&config)?;
    session.tool(
        "calibrate_usage",
        json!({
            "model": "codex", "five_hour_pct": 60, "weekly_pct": 1,
        }),
    )?;
    session.tool(
        "calibrate_usage",
        json!({
            "model": "agy", "five_hour_pct": 25, "weekly_pct": 50,
        }),
    )?;
    let result = session.tool(
        "route_task",
        json!({
            "prompt": "Summarize this folder", "working_dir": dir.path(),
        }),
    )?;
    assert_eq!(result["category"], "general");
    assert_eq!(result["attempts"][0]["model"], "agy");
    Ok(())
}

#[test]
fn streams_progress_and_gates_failover_after_timeout() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Long, Fixture::Success, Fixture::Success],
        3,
    )?;
    let mut session = Session::start(&config)?;
    session.tool("calibrate_usage", json!({"model": "agy", "weekly_pct": 75}))?;
    let response = session.call(
        "tools/call",
        json!({
            "name": "route_task",
            "arguments": args(dir.path()),
            "_meta": {"progressToken": "router-progress"},
        }),
    )?;
    let result = &response["structuredContent"];
    assert_eq!(result["status"], "confirmation_required", "{result}");
    assert_eq!(result["confirmation"]["model"], "agy");
    assert_eq!(result["attempts"][0]["status"], "timed_out");
    assert!(
        result["attempts"][0]["stdout"]
            .as_str()
            .unwrap()
            .contains("durable checkpoint")
    );
    let progress: Vec<_> = session
        .notifications
        .iter()
        .filter(|n| n["method"] == "notifications/progress")
        .collect();
    assert!(progress.len() >= 2, "{progress:?}");
    assert_eq!(progress[0]["params"]["progressToken"], "router-progress");
    Ok(())
}

#[test]
fn two_mcp_connections_share_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let mut first = Session::start(&config)?;
    let mut second = Session::start(&config)?;
    first.tool(
        "calibrate_usage",
        json!({"model": "codex", "weekly_pct": 75}),
    )?;
    let result = second.tool("route_task", args(dir.path()))?;
    assert_eq!(result["status"], "confirmation_required");
    second.tool("toggle_router", json!({"enabled": false}))?;
    assert_eq!(first.tool("get_usage_report", json!({}))?["enabled"], false);
    Ok(())
}

#[tokio::test]
async fn baton_discovery_authenticates_streams_and_cleans_up() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let mut session = Session::start(&config)?;
    let runtime = dir.path().join("state/runtime.json");
    let deadline = Instant::now() + WAIT;
    let descriptor: Value = loop {
        if let Ok(bytes) = std::fs::read(&runtime) {
            break serde_json::from_slice(&bytes)?;
        }
        ensure!(Instant::now() < deadline, "runtime.json was not created");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let base = format!("http://127.0.0.1:{}", descriptor["port"]);
    let token = descriptor["token"].as_str().context("token missing")?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()?;
    let endpoint = format!("{base}/v1/events");
    assert_eq!(client.get(&endpoint).send().await?.status(), 401);
    let task = session.tool("route_task", args(dir.path()))?;
    assert_eq!(task["status"], "completed");
    let events: Vec<Value> = client
        .get(&endpoint)
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(
        events
            .iter()
            .all(|event| event["task_id"] == task["task_id"])
    );
    assert!(events.iter().any(|event| event["kind"] == "stdout" && !event["output"].as_str().unwrap().is_empty()));
    let cursor = &events.last().context("no events")?["id"];
    let next: Vec<Value> = client
        .get(format!("{endpoint}?after={cursor}"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert!(next.is_empty());
    let usage: Value = client
        .get(format!("{base}/v1/usage"))
        .bearer_auth(token)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(usage["models"].as_array().context("models")?.len(), 3);

    drop(session.input.take());
    loop {
        if let Some(exit) = session.child.try_wait()? {
            assert!(exit.success());
            break;
        }
        ensure!(Instant::now() < deadline, "stdio server did not exit");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!runtime.exists());
    assert!(dir.path().join("state/state.db").is_file());
    Ok(())
}

#[test]
fn run_local_runs_commands_refuses_destructive_ones_and_records_the_run() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    // No model is listening: the runner must still run the commands and report them.
    let mut text = std::fs::read_to_string(&config)?;
    text.push_str("[local]\nendpoint = \"http://127.0.0.1:9\"\ntimeout_ms = 500\n");
    std::fs::write(&config, text)?;
    let mut session = Session::start(&config)?;
    let result = session.tool(
        "run_local",
        json!({
            "goal": "Print a greeting",
            "working_dir": dir.path(),
            "commands": ["echo hello-local"],
        }),
    )?;
    assert_eq!(result["status"], "completed", "{result}");
    assert_eq!(result["success"], true);
    assert_eq!(result["steps"][0]["exit_code"], 0);
    assert!(
        result["steps"][0]["output_tail"]
            .as_str()
            .unwrap()
            .contains("hello-local")
    );
    let status = session.tool(
        "get_task_status",
        json!({"task_id": result["task_id"], "verbose": true}),
    )?;
    assert_eq!(status["category"], "local_command");
    assert_eq!(status["attempts"][0]["model"], "local");

    let refused = session.tool(
        "run_local",
        json!({
            "goal": "Publish",
            "working_dir": dir.path(),
            "commands": ["git push origin main", "echo never"],
        }),
    )?;
    assert_eq!(refused["status"], "failed", "{refused}");
    assert!(refused["steps"][0]["refused"].is_string());
    assert_eq!(refused["steps"].as_array().unwrap().len(), 1);
    Ok(())
}

#[test]
fn queues_overlapping_work_waits_without_polling_and_cancels() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Long, Fixture::Success, Fixture::Success],
        20,
    )?;
    let mut session = Session::start(&config)?;
    let start = |session: &mut Session, files: Value| -> Result<String> {
        let mut request = args(dir.path());
        request["async_mode"] = true.into();
        request["files"] = files;
        let response = session.tool("route_task", request)?;
        assert_eq!(response["status"], "accepted", "{response}");
        Ok(response["task_id"].as_str().unwrap().to_string())
    };
    let first = start(&mut session, json!(["src/app.ts"]))?;
    let overlapping = start(&mut session, json!(["./SRC/app.ts"]))?;
    let separate = start(&mut session, json!(["src/other.ts"]))?;
    let deadline = Instant::now() + WAIT;
    loop {
        let queued = session.tool("get_task_status", json!({"task_id": overlapping}))?;
        let running = session.tool("get_task_status", json!({"task_id": separate}))?;
        if queued["status"] == "queued" && running["status"] == "running" {
            break;
        }
        ensure!(Instant::now() < deadline, "{queued} {running}");
        thread::sleep(Duration::from_millis(100));
    }
    let cancelled = session.tool("cancel_task", json!({"task_id": first}))?;
    assert_eq!(cancelled["result"], "cancelled", "{cancelled}");
    assert_eq!(cancelled["task"]["status"], "failed", "{cancelled}");
    let waited = session.tool(
        "wait_for_tasks",
        json!({"task_ids": [overlapping, separate], "all": true, "timeout_seconds": 60}),
    )?;
    assert_eq!(waited["returned_because"], "finished", "{waited}");
    for task in waited["tasks"].as_array().unwrap() {
        assert_ne!(task["status"], "running", "{waited}");
        assert!(
            task.get("attempts").is_none(),
            "digests carry no raw output"
        );
    }
    Ok(())
}

#[test]
fn overlapping_writers_in_a_git_repo_run_together_in_a_worktree() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src"))?;
    std::fs::write(repo.join("src/app.ts"), "export {};\n")?;
    let git = |args: &[&str]| -> Result<()> {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(&repo)
            .status()?;
        ensure!(status.success(), "git {args:?}");
        Ok(())
    };
    git(&["init", "-q"])?;
    git(&["add", "-A"])?;
    git(&["commit", "-qm", "init"])?;
    let config = config(
        dir.path(),
        [Fixture::Long, Fixture::Long, Fixture::Long],
        20,
    )?;
    let mut session = Session::start(&config)?;
    let start = |session: &mut Session| -> Result<String> {
        let mut request = args(&repo);
        request["async_mode"] = true.into();
        request["files"] = json!(["src/app.ts"]);
        let response = session.tool("route_task", request)?;
        assert_eq!(response["status"], "accepted", "{response}");
        Ok(response["task_id"].as_str().unwrap().to_string())
    };
    let first = start(&mut session)?;
    let second = start(&mut session)?;
    let deadline = Instant::now() + WAIT;
    loop {
        let a = session.tool("get_task_status", json!({"task_id": first}))?;
        let b = session.tool("get_task_status", json!({"task_id": second}))?;
        let claims = session.tool("list_claims", json!({}))?;
        let isolated = claims["claims"]
            .as_array()
            .unwrap()
            .iter()
            .any(|claim| claim["isolated"] == true);
        if a["status"] == "running" && b["status"] == "running" && isolated {
            break;
        }
        ensure!(Instant::now() < deadline, "{a} {b} {claims}");
        thread::sleep(Duration::from_millis(100));
    }
    for id in [&first, &second] {
        session.tool("cancel_task", json!({"task_id": id}))?;
    }
    Ok(())
}

#[test]
fn rotates_codex_accounts_before_spilling_over() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Quota, Fixture::Success, Fixture::Success],
        10,
    )?;
    let mut text = std::fs::read_to_string(&config)?;
    for name in ["one", "two"] {
        let home = toml::Value::String(dir.path().join(name).to_string_lossy().into_owned());
        text.push_str(&format!(
            "[[backends.codex.accounts]]\nname = \"{name}\"\nhome = {home}\n"
        ));
    }
    std::fs::write(&config, text)?;
    let mut session = Session::start(&config)?;
    let result = session.tool("route_task", args(dir.path()))?;
    let models: Vec<_> = result["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|attempt| attempt["model"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(models, ["codex", "codex", "agy"], "{result}");
    assert_eq!(result["status"], "completed", "{result}");
    // Spent accounts cool down on their own; Codex as a whole reads as cooling only once both are.
    let report = session.tool("get_usage_report", json!({}))?;
    assert!(
        report["models"][0]["cooldown_until_unix"].is_number(),
        "{report}"
    );
    Ok(())
}
