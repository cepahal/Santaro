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

const WAIT: Duration = Duration::from_secs(40);

struct Session {
    child: Child,
    input: Option<ChildStdin>,
    output: Receiver<String>,
    next_id: u64,
    notifications: Vec<Value>,
}

impl Session {
    fn start(config: &Path) -> Result<Self> {
        Self::start_with(config, json!({}), &[])
    }

    fn start_with(config: &Path, capabilities: Value, envs: &[(&str, String)]) -> Result<Self> {
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
            listener.local_addr()?.port()
        };
        let mut command = Command::new(env!("CARGO_BIN_EXE_santaro-router"));
        command
            .env("SANTARO_NO_LAUNCHER", "1")
            .envs(sealed_env(config.parent().unwrap()))
            .env_remove("LLM_ROUTER_CONFIG")
            .env_remove("SANTARO_WORKER_TASK")
            .env_remove("SANTARO_DEPTH")
            .env_remove("SANTARO_PARENT_BACKEND")
            .env_remove("SANTARO_CHAIN")
            .env_remove("SANTARO_RECEIPT");
        command.env("BATON_PORT", closed.to_string()).env(
            "SANTARO_URL_OPENER",
            format!("record:{}", config.with_file_name("opened.log").display()),
        );
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command
            .env("SANTARO_CONFIG", config)
            .env("CODEX_HOME", config.parent().unwrap_or(config))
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
                "capabilities": capabilities,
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
        let body = &response["structuredContent"];
        if let Some(status) = body["status"].as_str() {
            assert_eq!(
                response["isError"],
                !matches!(status, "completed" | "accepted" | "running" | "queued"),
                "{name}: {response}"
            );
        }
        Ok(body.clone())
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
    Incomplete,
    Denied,
    QuotaText,
    QuotaTextFail,
    Orphan,
    ReportsWhenAsked,
}

const ASKED: &str = "A failure report is required";
const GIVEN: &str = "Tried: ran the suite\nFailed: no database\nNext steps: start it";

fn answer(text: &str) -> Vec<Value> {
    vec![
        json!({"type": "item.completed", "item": {"type": "agent_message", "text": text}}),
        json!({"type": "result", "result": text}),
        json!({"event": "result", "result": {"status": "SUCCESS", "response": text}}),
    ]
}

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
        Fixture::Success | Fixture::Orphan => success(),
        Fixture::Incomplete => answer("SANTARO_STATUS: INCOMPLETE tests could not run"),
        Fixture::Denied => vec![json!({"event": "result", "result": {
            "status": "SUCCESS", "response": "",
            "denied_actions": [{"action": "command", "display_name": "Bash"}],
        }})],
        Fixture::QuotaText => [quoted_quota(), success()].concat(),
        Fixture::QuotaTextFail => quoted_quota(),
        Fixture::Fail | Fixture::Quota | Fixture::Long | Fixture::ReportsWhenAsked => Vec::new(),
    }
}

#[cfg(windows)]
fn command(fixture: Fixture) -> (String, Vec<String>) {
    let shell = Path::new(&std::env::var("SystemRoot").unwrap())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let command = match fixture {
        Fixture::Fail => "[Console]::WriteLine('first checkpoint'); exit 23",
        Fixture::Quota => "[Console]::Error.WriteLine('HTTP 429 quota exceeded'); exit 29",
        Fixture::Long => {
            "if ([Console]::In.ReadToEnd().Contains('A failure report is required')) { exit 0 }; [Console]::WriteLine('durable checkpoint'); Start-Sleep -Seconds 8"
        }
        _ => "",
    };
    let mut command = command.to_owned();
    if matches!(fixture, Fixture::ReportsWhenAsked) {
        let line = |text: &str| answer(text)[0].to_string();
        command = format!(
            "if ([Console]::In.ReadToEnd().Contains('{ASKED}')) {{ [Console]::WriteLine('{}') }} else {{ [Console]::WriteLine('{}') }}; exit 0",
            line(GIVEN),
            line("SANTARO_STATUS: INCOMPLETE stopped early")
        );
    }
    if command.is_empty() {
        for event in events(fixture) {
            command.push_str(&format!("[Console]::WriteLine('{event}'); "));
        }
        if matches!(fixture, Fixture::Orphan) {
            command.push_str("$s = New-Object System.Diagnostics.ProcessStartInfo 'powershell.exe', '-NoProfile -Command Start-Sleep 40'; $s.UseShellExecute = $false; [void][System.Diagnostics.Process]::Start($s); ");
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
        Fixture::Long => {
            "/usr/bin/grep -q 'A failure report is required' && exit 0; printf 'durable checkpoint\\n'; /bin/sleep 8"
        }
        _ => "",
    };
    let mut command = command.to_owned();
    if matches!(fixture, Fixture::ReportsWhenAsked) {
        let line = |text: &str| answer(text)[0].to_string();
        command = format!(
            "if /usr/bin/grep -q '{ASKED}'; then printf '%s\\n' '{}'; else printf '%s\\n' '{}'; fi; exit 0",
            line(GIVEN),
            line("SANTARO_STATUS: INCOMPLETE stopped early")
        );
    }
    if command.is_empty() {
        for event in events(fixture) {
            command.push_str(&format!("printf '%s\\n' '{event}'; "));
        }
        if matches!(fixture, Fixture::Orphan) {
            command.push_str("/bin/sleep 40 & ");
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
        "state_dir = {quoted_dir}\n[local]\nenabled = false\n[classifier]\nenabled = false\n[routing]\nworker_delegation = false\ncheckpoint_seconds = 1\ntimeout_seconds = {timeout_seconds}\n",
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

fn sealed_env(dir: &Path) -> Vec<(&'static str, String)> {
    let mut path = dir.to_string_lossy().into_owned();
    if let Some(root) = std::env::var_os("SystemRoot") {
        path.push(';');
        path.push_str(&Path::new(&root).join("System32").to_string_lossy());
    }
    let mut paths = std::env::split_paths(&path).collect::<Vec<_>>();
    if let Some(root) = std::env::var_os("SystemRoot") {
        paths.push(Path::new(&root).join("System32/WindowsPowerShell/v1.0"));
    }
    if let Some(parent) = std::env::var_os("PATH") {
        let git = if cfg!(windows) { "git.exe" } else { "git" };
        paths.extend(std::env::split_paths(&parent).find(|dir| {
            dir.join(git).is_file()
                && !["codex", "claude", "agy"].iter().any(|n| {
                    ["", ".exe", ".cmd", ".bat", ".com"]
                        .iter()
                        .any(|ext| dir.join(format!("{n}{ext}")).is_file())
                })
        }));
    }
    let path = std::env::join_paths(paths)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    vec![
        ("PATH", path),
        ("SANTARO_CODEX_STORE_LOOKUP", "off".into()),
        ("BATON_CODEX_BINARY", String::new()),
        ("USERPROFILE", dir.to_string_lossy().into_owned()),
        ("HOME", dir.to_string_lossy().into_owned()),
        (
            "LOCALAPPDATA",
            dir.join("local").to_string_lossy().into_owned(),
        ),
        (
            "npm_config_prefix",
            dir.join("npm").to_string_lossy().into_owned(),
        ),
    ]
}

fn config_missing(dir: &Path, gone: &[&str]) -> Result<std::path::PathBuf> {
    let path = config(dir, [Fixture::Success; 3], 10)?;
    let text = std::fs::read_to_string(&path)?;
    let mut out = String::new();
    let mut section = String::new();
    for line in text.lines() {
        if let Some(name) = line.strip_prefix("[backends.") {
            section = name.trim_end_matches(']').to_owned();
        }
        if line.starts_with("binary = ") && gone.contains(&section.as_str()) {
            let absent = dir.join(format!("not-installed/{section}.exe"));
            out.push_str(&format!(
                "binary = {}\n",
                toml::Value::String(absent.to_string_lossy().into_owned())
            ));
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    std::fs::write(&path, out)?;
    Ok(path)
}

fn args(dir: &Path) -> Value {
    json!({
        "prompt": "Review a feature", "read_only": true,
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
    assert_eq!(names.len(), 16);
    for tool in [
        "route_task",
        "list_models",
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
fn a_failed_backend_stops_the_task_instead_of_failing_over() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Fail, Fixture::Success, Fixture::Success],
        10,
    )?;
    let mut session = Session::start(&config)?;
    let result = session.tool("route_task", args(dir.path()))?;
    assert_eq!(result["status"], "failed", "{result}");
    let attempts = result["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 1, "{result}");
    assert_eq!(attempts[0]["model"], "codex");
    assert_eq!(attempts[0]["exit_code"], 23);
    let reason = result["reason"].as_str().unwrap();
    assert!(
        reason.contains("stopped instead of failing over"),
        "{reason}"
    );
    assert!(reason.contains("codex: CLI exited"), "{reason}");
    Ok(())
}

#[test]
fn a_delegation_flow_limits_the_backend_and_records_each_delegation() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Success, Fixture::Success, Fixture::Success],
        10,
    )?;
    let receipt = dir.path().join("delegated.txt");
    let mut session = Session::start_with(
        &config,
        json!({}),
        &[
            ("SANTARO_CHAIN", r#"[{"backend":"claude"}]"#.to_owned()),
            ("SANTARO_RECEIPT", receipt.display().to_string()),
        ],
    )?;
    let task = json!({"prompt": "Review a feature", "read_only": true, "working_dir": dir.path()});
    let mut outside = task.clone();
    outside["preferred_model"] = "codex".into();
    let refused = session.tool("route_task", outside)?;
    assert_eq!(refused["status"], "unavailable", "{refused}");
    let reason = refused["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("only allows preferred_model=\"claude\""),
        "{reason}"
    );
    assert_eq!(
        std::fs::read_to_string(&receipt)?,
        "",
        "the record opens with the router and a refused task is not a delegation"
    );
    let done = session.tool("route_task", task)?;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["attempts"][0]["model"], "claude", "{done}");
    let recorded = std::fs::read_to_string(&receipt)?;
    assert_eq!(recorded.lines().count(), 1, "{recorded}");
    assert!(recorded.trim_end().ends_with(" claude"), "{recorded}");
    Ok(())
}

#[test]
fn a_worker_delegates_to_the_next_layer_without_recording_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Success, Fixture::Success, Fixture::Success],
        10,
    )?;
    let receipt = dir.path().join("delegated.txt");
    let mut session = Session::start_with(
        &config,
        json!({}),
        &[
            (
                "SANTARO_CHAIN",
                r#"[{"backend":"claude"},{"backend":"agy"}]"#.to_owned(),
            ),
            ("SANTARO_DEPTH", "1".to_owned()),
            ("SANTARO_RECEIPT", receipt.display().to_string()),
        ],
    )?;
    let task = json!({"prompt": "Review a feature", "read_only": true, "working_dir": dir.path()});
    let done = session.tool("route_task", task)?;
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["attempts"][0]["model"], "agy", "{done}");
    assert!(!receipt.exists());
    Ok(())
}

#[test]
fn a_quota_error_still_spills_to_the_next_backend() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Quota, Fixture::Success, Fixture::Success],
        10,
    )?;
    let mut session = Session::start(&config)?;
    let result = session.tool("route_task", args(dir.path()))?;
    assert_eq!(result["status"], "completed", "{result}");
    let attempts = result["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["model"], "codex");
    assert_eq!(attempts[0]["exit_code"], 29);
    assert!(
        attempts[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("CLI reported a rate or quota limit"),
        "{result}"
    );
    assert_eq!(attempts[1]["model"], "agy");
    let report = session.tool("get_usage_report", json!({}))?;
    assert!(report["models"][0]["cooldown_until_unix"].is_number());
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
    assert_eq!(result["status"], "incomplete", "{result}");
    let attempts = result["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0]["status"], "incomplete");
    assert_eq!(attempts[0]["exit_code"], 0);
    let report = attempts[0]["reason"].as_str().unwrap();
    assert!(report.starts_with("tests could not run"), "{report}");
    for part in ["Failure report (codex", "Tried:", "Failed:", "Next steps:"] {
        assert!(report.contains(part), "{report}");
    }
    assert_eq!(attempts[1]["model"], "agy");
    assert_eq!(attempts[1]["status"], "incomplete");
    let report = session.tool("get_usage_report", json!({}))?;
    for model in report["models"].as_array().unwrap() {
        assert!(model["cooldown_until_unix"].is_null(), "{model}");
    }
    Ok(())
}

#[test]
fn stays_incomplete_with_reasons_when_no_backend_finishes() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Incomplete, Fixture::Denied, Fixture::Fail],
        10,
    )?;
    let mut session = Session::start(&config)?;
    let result = session.tool("route_task", args(dir.path()))?;
    assert_eq!(result["status"], "incomplete", "{result}");
    let reason = result["reason"].as_str().unwrap();
    for part in [
        "codex: tests could not run",
        "agy: PERMISSION_DENIED",
        "Failure report (codex",
        "Failure report (agy",
        "Next steps:",
        "preferred_model=\"ollama\"",
    ] {
        assert!(reason.contains(part), "{reason}");
    }
    Ok(())
}

#[test]
fn a_worker_that_skips_the_report_is_asked_for_it() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::ReportsWhenAsked; 3], 10)?;
    let mut session = Session::start(&config)?;
    let mut task = args(dir.path());
    task["no_failover"] = true.into();
    let result = session.tool("route_task", task)?;
    let reason = result["reason"].as_str().unwrap();
    for part in [
        "Failure report (codex, written by the worker)",
        "Tried: ran the suite",
        "Failed: no database",
        "Next steps: start it",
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
    assert_eq!(result["status"], "failed", "{result}");
    let attempts = result["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 1);
    assert!(
        attempts[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("CLI exited"),
        "{result}"
    );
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
            "prompt": "Summarize this folder", "read_only": true, "working_dir": dir.path(),
        }),
    )?;
    assert_eq!(result["category"], "general");
    assert_eq!(result["attempts"][0]["model"], "agy");
    Ok(())
}

#[test]
fn streams_progress_and_stops_after_timeout() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Long, Fixture::Success, Fixture::Success],
        6,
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
    assert_eq!(response["isError"], true);
    assert_eq!(result["status"], "timed_out", "{result}");
    assert_eq!(result["attempts"].as_array().unwrap().len(), 1);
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
fn finishes_when_the_cli_exits_even_if_a_leftover_process_holds_its_output() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Orphan, Fixture::Success, Fixture::Success],
        60,
    )?;
    let mut session = Session::start(&config)?;
    let started = std::time::Instant::now();
    let result = session.tool("route_task", args(dir.path()))?;
    assert_eq!(result["status"], "completed", "{result}");
    assert!(
        started.elapsed() < Duration::from_secs(25),
        "waited {:?} for a process the CLI left behind",
        started.elapsed()
    );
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
    let mut text = std::fs::read_to_string(&config)?;
    text = text.replace("[local]\nenabled = false\n", "");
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
        request["read_only"] = false.into();
        request["files"] = files;
        let response = session.tool("route_task", request)?;
        assert_eq!(response["status"], "accepted", "{response}");
        Ok(response["task_id"].as_str().unwrap().to_string())
    };
    let first = start(&mut session, json!(["src/app.ts"]))?;
    let same_file = if cfg!(target_os = "linux") {
        "./src/app.ts"
    } else {
        "./SRC/app.ts"
    };
    let overlapping = start(&mut session, json!([same_file]))?;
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
        request["read_only"] = false.into();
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
    let report = session.tool("get_usage_report", json!({}))?;
    assert!(
        report["models"][0]["cooldown_until_unix"].is_number(),
        "{report}"
    );
    Ok(())
}

#[test]
fn open_baton_without_mcp_apps_reports_the_failure_honestly() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let mut session = Session::start(&config)?;
    let response = session.call("tools/call", json!({"name": "open_baton", "arguments": {}}))?;
    assert_eq!(response["isError"], true, "{response}");
    let text = response["content"][0]["text"].as_str().unwrap_or_default();
    assert!(text.starts_with("Could not open Baton"), "{text}");
    assert!(!text.contains("Opened Baton"), "{text}");
    assert!(!dir.path().join("opened.log").exists());
    Ok(())
}

#[test]
fn open_baton_falls_back_to_the_opener_without_mcp_apps() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let baton = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = baton.local_addr()?.port();
    let mut session = Session::start_with(&config, json!({}), &[("BATON_PORT", port.to_string())])?;
    let response = session.call("tools/call", json!({"name": "open_baton", "arguments": {}}))?;
    assert!(response["isError"] != true, "{response}");
    assert!(
        response["_meta"]["ui"]["resourceUri"].is_null(),
        "{response}"
    );
    assert!(response["structuredContent"].is_null(), "{response}");
    let opened = std::fs::read_to_string(dir.path().join("opened.log"))?;
    assert_eq!(opened.trim(), format!("http://127.0.0.1:{port}/?sidebar"));
    Ok(())
}

#[test]
fn force_override_runs_the_preferred_backend_past_its_own_five_hour_limit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let mut session = Session::start(&config)?;
    for model in ["codex", "agy", "claude"] {
        session.tool(
            "calibrate_usage",
            json!({"model": model, "five_hour_pct": 100}),
        )?;
    }
    let task = json!({"prompt": "Review a feature", "read_only": true, "working_dir": dir.path()});
    let blocked = session.tool("route_task", task.clone())?;
    assert_eq!(blocked["status"], "unavailable", "{blocked}");
    let reason = blocked["reason"].as_str().unwrap_or_default();
    assert!(reason.contains("five-hour limit"), "{blocked}");
    assert!(
        reason.contains("claude:"),
        "every backend is named: {blocked}"
    );

    for model in ["claude", "agy"] {
        let mut forced = task.clone();
        forced["preferred_model"] = model.into();
        forced["force_override"] = true.into();
        let result = session.tool("route_task", forced)?;
        assert_eq!(result["status"], "completed", "{model}: {result}");
        assert_eq!(result["attempts"][0]["model"], model, "{result}");
        assert_eq!(
            result["attempts"].as_array().unwrap().len(),
            1,
            "the forced backend is tried first, not after a failure: {result}"
        );
    }
    Ok(())
}

#[test]
fn force_override_waives_a_cooldown_on_the_preferred_backend() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Quota, Fixture::Success, Fixture::Success],
        10,
    )?;
    let mut session = Session::start(&config)?;
    let first = session.tool("route_task", args(dir.path()))?;
    assert_eq!(first["status"], "completed", "{first}");
    assert_eq!(first["attempts"][0]["model"], "codex");
    let report = session.tool("get_usage_report", json!({}))?;
    assert!(
        report["models"][0]["cooldown_until_unix"].is_number(),
        "codex should be cooling down: {report}"
    );
    let mut forced = args(dir.path());
    forced["force_override"] = true.into();
    let result = session.tool("route_task", forced)?;
    assert_eq!(
        result["attempts"][0]["model"], "codex",
        "the cooling-down backend is still tried first when forced: {result}"
    );
    Ok(())
}

#[test]
fn usage_reports_unknown_windows_as_unknown() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let mut session = Session::start(&config)?;
    let report = session.tool("get_usage_report", json!({}))?;
    for model in report["models"].as_array().unwrap() {
        assert!(model["five_hour_pct"].is_null(), "{model}");
        assert_eq!(model["five_hour_source"], "unknown", "{model}");
        assert_eq!(model["weekly_source"], "unknown", "{model}");
    }
    session.tool("route_task", args(dir.path()))?;
    let report = session.tool("get_usage_report", json!({}))?;
    let codex = &report["models"][0];
    assert!(codex["five_hour_pct"].is_null(), "{codex}");
    assert!(codex["load"].as_f64().unwrap() > 0.0, "{codex}");

    session.tool(
        "calibrate_usage",
        json!({"model": "codex", "five_hour_pct": 64}),
    )?;
    let report = session.tool("get_usage_report", json!({}))?;
    assert_eq!(report["models"][0]["five_hour_pct"], 64.0);
    assert_eq!(report["models"][0]["five_hour_source"], "calibrated");
    Ok(())
}

#[test]
fn a_backend_with_no_executable_is_skipped_instead_of_failing_the_task() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config_missing(dir.path(), &["codex"])?;
    let mut session = Session::start_with(&config, json!({}), &sealed_env(dir.path()))?;
    let mut request = args(dir.path());
    request.as_object_mut().unwrap().remove("preferred_model");
    let result = session.tool("route_task", request.clone())?;
    assert_eq!(result["status"], "completed", "{result}");
    let models: Vec<_> = result["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|attempt| attempt["model"].as_str().unwrap())
        .collect();
    assert!(
        !models.contains(&"codex"),
        "codex cannot launch, so it is never attempted: {models:?}"
    );

    let mut forced = request;
    forced["force_override"] = true.into();
    let result = session.tool("route_task", forced)?;
    assert_eq!(result["status"], "completed", "{result}");
    assert_ne!(result["attempts"][0]["model"], "codex", "{result}");
    Ok(())
}

#[test]
fn no_installed_backend_reports_why_each_one_is_missing() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config_missing(dir.path(), &["codex", "agy", "claude"])?;
    let mut session = Session::start_with(&config, json!({}), &sealed_env(dir.path()))?;
    let mut request = args(dir.path());
    request.as_object_mut().unwrap().remove("preferred_model");
    let result = session.tool("route_task", request)?;
    assert_eq!(result["status"], "unavailable", "{result}");
    let reason = result["reason"].as_str().unwrap_or_default();
    for model in ["codex", "agy", "claude"] {
        assert!(reason.contains(model), "{model} unnamed: {reason}");
        assert!(
            reason.contains(&format!("[backends.{model}].binary")),
            "no config key to fix: {reason}"
        );
    }
    assert!(reason.contains("not installed"), "{reason}");
    Ok(())
}

#[test]
fn open_baton_returns_the_app_when_the_client_advertises_mcp_apps() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let capabilities = json!({"extensions": {"io.modelcontextprotocol/ui": {
        "mimeTypes": ["text/html;profile=mcp-app"]
    }}});
    let mut session = Session::start_with(&config, capabilities, &[])?;
    let response = session.call("tools/call", json!({"name": "open_baton", "arguments": {}}))?;
    assert_eq!(
        response["_meta"]["ui"]["resourceUri"], "ui://santaro/baton",
        "{response}"
    );
    assert!(
        !dir.path().join("opened.log").exists(),
        "no fallback expected"
    );
    Ok(())
}

#[test]
fn an_unconfigured_preferred_backend_is_a_hard_stop() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let mut session = Session::start(&config)?;
    let mut request = args(dir.path());
    request["preferred_model"] = json!("opencode");
    let result = session.tool("route_task", request)?;
    assert_eq!(result["status"], "unavailable", "{result}");
    let reason = result["reason"].as_str().unwrap();
    assert!(
        reason.contains("preferred_model opencode cannot run"),
        "{reason}"
    );
    Ok(())
}

#[test]
fn a_preferred_local_model_is_retried_after_its_own_failure() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    add_opencode(&config, Fixture::Fail)?;
    let mut session = Session::start(&config)?;
    let mut request = args(dir.path());
    request["preferred_model"] = json!("opencode");
    for run in 0..2 {
        let result = session.tool("route_task", request.clone())?;
        let attempts = result["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 1, "run {run}: {result}");
        assert_eq!(attempts[0]["model"], "opencode", "run {run}: {result}");
        assert_eq!(result["status"], "failed", "run {run}: {result}");
    }
    Ok(())
}

fn add_opencode(config: &Path, fixture: Fixture) -> Result<()> {
    let (binary, mut args) = command(fixture);
    if let Some(script) = args.last_mut() {
        script.push_str(" #");
    }
    args.extend(["--dir".to_owned(), ".".to_owned()]);
    let binary = toml::Value::String(binary);
    let args = toml::Value::Array(args.into_iter().map(toml::Value::String).collect());
    let mut text = std::fs::read_to_string(config)?;
    text.push_str(&format!(
        "[backends.opencode]\nbinary = {binary}\nargs = {args}\nstdin_prompt = true\nfive_hour_capacity = 100\nweekly_capacity = 500\n"
    ));
    std::fs::write(config, text)?;
    Ok(())
}

#[test]
fn unfinished_work_pinned_to_the_local_model_stays_local() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    add_opencode(&config, Fixture::Incomplete)?;
    let mut session = Session::start(&config)?;
    let mut request = args(dir.path());
    request["preferred_model"] = json!("opencode");
    let result = session.tool("route_task", request)?;
    assert_eq!(result["status"], "incomplete", "{result}");
    let attempts = result["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 3, "{result}");
    assert!(
        attempts
            .iter()
            .all(|attempt| attempt["model"] == "opencode"),
        "{result}"
    );
    let reason = result["reason"].as_str().unwrap();
    assert!(reason.contains("did not finish in 3 tries"), "{reason}");
    Ok(())
}

#[test]
fn an_agy_failure_returns_to_the_orchestrator_with_rerouting_instructions() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(
        dir.path(),
        [Fixture::Success, Fixture::Quota, Fixture::Success],
        10,
    )?;
    let mut session = Session::start(&config)?;
    let mut request = args(dir.path());
    request["preferred_model"] = json!("agy");
    let result = session.tool("route_task", request)?;
    let attempts = result["attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 1, "no other cloud CLI is tried: {result}");
    assert_eq!(attempts[0]["model"], "agy");
    let reason = result["reason"].as_str().unwrap();
    assert!(reason.contains("preferred_model=\"ollama\""), "{reason}");
    assert!(reason.contains("preferred_model=\"claude\""), "{reason}");
    Ok(())
}

fn isolated_delegate(dir: &Path, config: &Path) -> Result<Command> {
    let prompt = dir.join("request.txt");
    std::fs::write(&prompt, "Update the source")?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_santaro-router"));
    command
        .envs(sealed_env(dir))
        .env("SANTARO_CONFIG", config)
        .env("CODEX_HOME", dir)
        .env("AGENTLINK_HOME", dir)
        .env_remove("SANTARO_RELAY_URL")
        .env_remove("SANTARO_PARENT_BACKEND")
        .env_remove("LLM_ROUTER_CONFIG")
        .arg("delegate")
        .arg("--dir")
        .arg(dir)
        .arg("--prompt-file")
        .arg(prompt);
    Ok(command)
}

#[test]
fn delegate_keeps_the_digest_and_reports_failure_to_the_shell() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Fail; 3], 10)?;
    let result = isolated_delegate(dir.path(), &config)?
        .args(["--model", "codex"])
        .output()?;
    assert!(!result.status.success());
    let digest: Value = serde_json::from_slice(&result.stdout)?;
    assert_eq!(digest["status"], "failed");
    assert_eq!(digest["latest"]["model"], "codex");
    let result = isolated_delegate(dir.path(), &config)?
        .env("SANTARO_PARENT_BACKEND", "codex")
        .env_remove("SANTARO_RELAY_CHILD")
        .output()?;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("requires the Santaro relay"));
    Ok(())
}

#[test]
fn completion_marker_does_not_prove_changes_or_passing_checks() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let config = config(dir.path(), [Fixture::Success; 3], 10)?;
    let mut session = Session::start(&config)?;
    let mut request = args(dir.path());
    request["read_only"] = false.into();
    request["files"] = json!(["unmodified.txt"]);
    request["no_failover"] = true.into();
    let result = session.tool("route_task", request.clone())?;
    assert_eq!(result["status"], "incomplete", "{result}");
    assert!(
        result["reason"]
            .as_str()
            .unwrap()
            .contains("No content changed")
    );
    request["read_only"] = true.into();
    request["verify"] = "exit 19".into();
    let result = session.tool("route_task", request)?;
    assert_eq!(result["status"], "incomplete", "{result}");
    assert!(
        result["reason"]
            .as_str()
            .unwrap()
            .contains("Verification failed")
    );
    let response = session.call(
        "tools/call",
        json!({"name":"wait_for_tasks","arguments":{"task_ids":[result["task_id"]]}}),
    )?;
    assert_eq!(response["isError"], true);
    Ok(())
}

fn mock_ollama(replies: Vec<Value>) -> Result<String> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    thread::spawn(move || -> std::io::Result<()> {
        use std::io::Read;
        for reply in replies {
            let (mut stream, _) = listener.accept()?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let mut input = BufReader::new(&mut stream);
            let mut size = 0;
            for line in input.by_ref().lines() {
                let line = line?;
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
                    size = n.parse().unwrap();
                }
            }
            input.read_exact(&mut vec![0; size])?;
            let body = reply.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )?;
        }
        Ok(())
    });
    Ok(endpoint)
}

fn local_config(dir: &Path, url: &str) -> Result<std::path::PathBuf> {
    let path = config(dir, [Fixture::Success; 3], 10)?;
    let text = std::fs::read_to_string(&path)?.replace(
        "[local]\nenabled = false",
        &format!("[local]\nenabled = true\nendpoint = '{url}'\ntimeout_ms = 2500"),
    );
    std::fs::write(&path, text)?;
    Ok(path)
}

#[test]
fn stopped_ollama_and_missing_model_cannot_spill_to_the_cloud() -> Result<()> {
    let closed = std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?;
    for (url, reason, model) in [
        (format!("http://{closed}"), "Start Ollama", "ollama"),
        (
            mock_ollama(vec![json!({"models":[]})])?,
            "ollama pull qwen3.5:4b",
            "opencode",
        ),
    ] {
        let dir = tempfile::tempdir()?;
        let config = local_config(dir.path(), &url)?;
        let mut session = Session::start(&config)?;
        let result = session.tool(
            "route_task",
            json!({"prompt":"Edit a file","preferred_model":model,"working_dir":dir.path()}),
        )?;
        assert_eq!(result["status"], "failed", "{result}");
        assert_eq!(result["attempts"].as_array().unwrap().len(), 1);
        assert_eq!(result["attempts"][0]["model"], "ollama");
        assert!(
            result["reason"].as_str().unwrap().contains(reason),
            "{result}"
        );
    }
    Ok(())
}

#[test]
fn native_editing_uses_real_files_and_rejects_read_then_finish() -> Result<()> {
    for write in [true, false] {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("example.txt");
        std::fs::write(&file, "original")?;
        let answer = |call: Value| json!({"message":{"content":call.to_string()}});
        let mut replies = vec![
            json!({"models":[{"name":"qwen3.5:4b"}]}),
            json!({}),
            answer(json!({"action":"read_file","path":"example.txt"})),
        ];
        if write {
            replies.push(answer(json!({"action":"edit_file","path":"example.txt","search":"original","text":"updated"})));
        }
        replies.push(answer(json!({"action":"finish","text":"Done"})));
        let config = local_config(dir.path(), &mock_ollama(replies)?)?;
        let mut session = Session::start(&config)?;
        let result=session.tool("run_local",json!({"goal":"Update example.txt","files":["example.txt"],"working_dir":dir.path(),"verify":"echo checked"}))?;
        assert_eq!(
            result["status"],
            if write { "completed" } else { "incomplete" },
            "{result}"
        );
        assert_eq!(
            std::fs::read_to_string(file)?,
            if write { "updated" } else { "original" }
        );
        assert_eq!(result["attempts"].as_array().unwrap().len(), 1);
    }
    Ok(())
}

#[test]
fn current_config_ignores_bogus_legacy_and_rejects_conflicts() -> Result<()> {
    let home = tempfile::tempdir()?;
    let dir = home.path().join(".config/santaro");
    std::fs::create_dir_all(&dir)?;
    let path = config(&dir, [Fixture::Success; 3], 10)?;
    let legacy = home.path().join("old.toml");
    let mut command = isolated_delegate(home.path(), &path)?;
    command
        .env_remove("SANTARO_CONFIG")
        .env("LLM_ROUTER_CONFIG", &legacy)
        .arg("--read-only");
    let result = command.output()?;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    std::fs::write(&legacy, "[stale]")?;
    let result = command.output()?;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("Conflicting configs"));
    Ok(())
}
