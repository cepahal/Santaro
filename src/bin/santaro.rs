//! `santaro`: the launcher MCP hosts run. It keeps the host's stdio connection open and runs
//! `santaro-router` behind it, swapping in a new build as soon as one lands.
//!
//! Why: the host (Claude Desktop, Claude Code, Codex) starts its MCP servers once and keeps them
//! for the whole session, and Windows locks a running exe, so every Santaro change used to mean
//! closing every host and building into a side directory. Now:
//!
//! - The router runs from a copy in `<temp>/santaro-run/`, so nothing locks
//!   `target/release/santaro-router.exe` and a plain `cargo build --release` just works.
//! - The launcher watches that exe. When a new build has settled it starts the new router,
//!   replays the host's `initialize` handshake to it, and sends new requests there.
//! - Requests already running on the old router finish there (a long route_task is not cut
//!   off); the old router exits once it has none left.
//! - The host gets `notifications/tools/list_changed`, so new or changed tools show up.
//!
//! A new build that fails to start is a hard stop for the swap: the old router keeps serving and
//! the host gets an error log message saying why. A router that dies on its own is restarted
//! once; a second crash in a row ends the launcher with the error.
//!
//! The launcher itself changes rarely. Rebuilding it still needs a host restart.

#[path = "../unlock.rs"]
mod unlock;

use serde_json::{Value, json};
use std::{
    collections::HashMap,
    env, fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{Mutex, mpsc},
};

const POLL: Duration = Duration::from_millis(1000);
/// A build counts as finished once the exe has not changed for this long.
const SETTLE: Duration = Duration::from_millis(1500);
const HANDSHAKE: Duration = Duration::from_secs(60);

fn log(message: &str) {
    eprintln!("[santaro launcher] {message}");
}

/// The router exe to run: `SANTARO_WORKER`, else `santaro-router` next to this launcher.
fn worker_path(me: &Path) -> anyhow::Result<PathBuf> {
    if let Some(path) = env::var_os("SANTARO_WORKER") {
        return Ok(PathBuf::from(path));
    }
    let name = if cfg!(windows) {
        "santaro-router.exe"
    } else {
        "santaro-router"
    };
    Ok(me.with_file_name(name))
}

fn stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Copies the build to a private file so the original stays free for cargo to overwrite.
fn snapshot(worker: &Path, generation: u64) -> anyhow::Result<PathBuf> {
    let dir = env::temp_dir().join("santaro-run");
    fs::create_dir_all(&dir)?;
    // Old copies whose routers have exited can be deleted; running ones are locked and stay.
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let _ = fs::remove_file(entry.path());
        }
    }
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let copy = dir.join(format!(
        "santaro-router-{}-{generation}{ext}",
        std::process::id()
    ));
    fs::copy(worker, &copy)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o755))?;
    }
    Ok(copy)
}

/// Where a message goes back to the host from, and which router owns an id.
#[derive(Default)]
struct Routes {
    /// Host request id (as JSON text) → router generation that is answering it.
    host_requests: HashMap<String, u64>,
    /// Router-initiated request id → generation, so the host's reply goes back to it.
    router_requests: HashMap<String, u64>,
}

struct Worker {
    generation: u64,
    stdin: ChildStdin,
    child: Child,
}

struct State {
    current: Option<Worker>,
    /// Routers being drained after a swap: they finish what they started, then exit.
    draining: Vec<Worker>,
    routes: Routes,
    /// The host's `initialize` request and `initialized` notification, replayed to new routers.
    initialize: Option<Value>,
    initialized: Option<Value>,
    out: mpsc::UnboundedSender<String>,
}

enum Event {
    /// A line from a router's stdout.
    Line(u64, String),
    /// A router's stdout closed.
    Exited(u64),
}

fn id_key(message: &Value) -> Option<String> {
    message.get("id").map(Value::to_string)
}

fn is_request(message: &Value) -> bool {
    message.get("method").is_some() && message.get("id").is_some()
}

fn is_response(message: &Value) -> bool {
    message.get("method").is_none() && message.get("id").is_some()
}

async fn send(stdin: &mut ChildStdin, message: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_string(message).expect("JSON values serialize");
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await
}

fn spawn(
    launcher: &Path,
    worker: &Path,
    generation: u64,
    events: mpsc::UnboundedSender<Event>,
) -> anyhow::Result<Worker> {
    let copy = snapshot(worker, generation)?;
    let mut child = Command::new(&copy)
        .args(env::args_os().skip(1))
        // Nested routers (agy/claude workers) launch this launcher, not the private copy.
        .env("SANTARO_LAUNCHER", launcher)
        .env("SANTARO_NO_REBUILD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| anyhow::anyhow!("could not start {}: {error}", copy.display()))?;
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if events.send(Event::Line(generation, line)).is_err() {
                return;
            }
        }
        let _ = events.send(Event::Exited(generation));
    });
    Ok(Worker {
        generation,
        stdin,
        child,
    })
}

fn notify_host(state: &State, level: &str, text: &str) {
    log(text);
    let message = json!({
        "jsonrpc": "2.0",
        "method": "notifications/message",
        "params": { "level": level, "logger": "santaro", "data": text },
    });
    let _ = state.out.send(message.to_string());
}

/// Starts a router and replays the handshake; returns once it answered `initialize`.
async fn start_router(
    state: &Arc<Mutex<State>>,
    worker: &Path,
    generation: u64,
    events: &mpsc::UnboundedSender<Event>,
    handshakes: &Arc<Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Value>>>>,
) -> anyhow::Result<Worker> {
    let launcher = LAUNCHER.get().expect("set at startup");
    let mut router = spawn(launcher, worker, generation, events.clone())?;
    let (initialize, initialized) = {
        let state = state.lock().await;
        (state.initialize.clone(), state.initialized.clone())
    };
    let Some(mut initialize) = initialize else {
        return Ok(router);
    };
    initialize["id"] = json!(format!("santaro-launcher-init-{generation}"));
    let (tx, rx) = tokio::sync::oneshot::channel();
    handshakes.lock().await.insert(generation, tx);
    send(&mut router.stdin, &initialize).await?;
    let reply = tokio::time::timeout(HANDSHAKE, rx)
        .await
        .map_err(|_| anyhow::anyhow!("no initialize reply within {}s", HANDSHAKE.as_secs()))?
        .map_err(|_| anyhow::anyhow!("the new router exited during startup (see its log above)"))?;
    if let Some(error) = reply.get("error") {
        anyhow::bail!("the new router refused initialize: {error}");
    }
    if let Some(initialized) = initialized {
        send(&mut router.stdin, &initialized).await?;
    }
    Ok(router)
}

/// Lets drained routers with nothing left to answer exit: closing stdin ends an MCP server.
async fn retire_idle(state: &Arc<Mutex<State>>) {
    let mut guard = state.lock().await;
    let State {
        draining, routes, ..
    } = &mut *guard;
    let busy = |generation: u64| {
        routes
            .host_requests
            .values()
            .any(|owner| *owner == generation)
    };
    let (idle, still): (Vec<Worker>, Vec<Worker>) = draining
        .drain(..)
        .partition(|worker| !busy(worker.generation));
    *draining = still;
    for Worker {
        generation,
        stdin,
        mut child,
    } in idle
    {
        drop(stdin);
        tokio::spawn(async move {
            if tokio::time::timeout(Duration::from_secs(30), child.wait())
                .await
                .is_err()
            {
                log(&format!(
                    "router {generation} did not exit after its stdin closed; killing it"
                ));
                let _ = child.kill().await;
            }
        });
    }
}

/// This launcher's own path, before `unlock_self` moved the running image aside.
static LAUNCHER: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Free our own path so `cargo build` can rebuild the launcher while it runs.
    let me = match unlock::unlock_self() {
        Ok(me) => me,
        Err(error) => {
            log(&format!(
                "could not move the running launcher aside ({error}); `cargo build` cannot replace santaro.exe until it exits"
            ));
            env::current_exe()?
        }
    };
    let _ = LAUNCHER.set(me.clone());
    let worker = worker_path(&me)?;
    anyhow::ensure!(
        worker.is_file(),
        "santaro-router not found at {} (build it with `cargo build --release`, or set SANTARO_WORKER)",
        worker.display()
    );

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(mut line) = out_rx.recv().await {
            line.push('\n');
            if stdout.write_all(line.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
                std::process::exit(0);
            }
        }
    });

    let (events_tx, mut events_rx) = mpsc::unbounded_channel::<Event>();
    let handshakes: Arc<Mutex<HashMap<u64, tokio::sync::oneshot::Sender<Value>>>> = Arc::default();
    let first = spawn(&me, &worker, 0, events_tx.clone())?;
    let state = Arc::new(Mutex::new(State {
        current: Some(first),
        draining: Vec::new(),
        routes: Routes::default(),
        initialize: None,
        initialized: None,
        out: out_tx,
    }));

    // Router → host.
    {
        let state = state.clone();
        let handshakes = handshakes.clone();
        let worker = worker.clone();
        let events_tx = events_tx.clone();
        tokio::spawn(async move {
            let mut crashes = 0u32;
            while let Some(event) = events_rx.recv().await {
                match event {
                    Event::Line(generation, line) => {
                        let Ok(mut message) = serde_json::from_str::<Value>(&line) else {
                            log(&format!(
                                "router {generation} wrote a non-JSON line: {line}"
                            ));
                            continue;
                        };
                        let key = id_key(&message);
                        if is_response(&message)
                            && let Some(key) = &key
                            && key.contains("santaro-launcher-init-")
                        {
                            if let Some(tx) = handshakes.lock().await.remove(&generation) {
                                let _ = tx.send(message);
                            }
                            continue;
                        }
                        let mut guard = state.lock().await;
                        if is_response(&message) {
                            if let Some(key) = &key {
                                guard.routes.host_requests.remove(key);
                            }
                            // Advertise tools.listChanged so hosts refetch tools after a swap.
                            if let Some(tools) = message
                                .pointer_mut("/result/capabilities")
                                .and_then(Value::as_object_mut)
                            {
                                let tools = tools.entry("tools").or_insert_with(|| json!({}));
                                if let Some(tools) = tools.as_object_mut() {
                                    tools.insert("listChanged".into(), json!(true));
                                }
                            }
                        } else if is_request(&message)
                            && let Some(key) = key
                        {
                            guard.routes.router_requests.insert(key, generation);
                        }
                        let _ = guard.out.send(message.to_string());
                        drop(guard);
                        crashes = 0;
                        retire_idle(&state).await;
                    }
                    Event::Exited(generation) => {
                        if let Some(tx) = handshakes.lock().await.remove(&generation) {
                            drop(tx);
                        }
                        let mut guard = state.lock().await;
                        guard.draining.retain(|w| w.generation != generation);
                        // Fail what the dead router was answering, so the host is not left waiting.
                        let lost: Vec<String> = guard
                            .routes
                            .host_requests
                            .iter()
                            .filter(|(_, owner)| **owner == generation)
                            .map(|(key, _)| key.clone())
                            .collect();
                        for key in lost {
                            guard.routes.host_requests.remove(&key);
                            let id: Value = serde_json::from_str(&key).unwrap_or(Value::Null);
                            let error = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"Santaro's router exited while handling this request; see the Santaro log. It has been restarted, so retry."}});
                            let _ = guard.out.send(error.to_string());
                        }
                        let was_current = guard
                            .current
                            .as_ref()
                            .is_some_and(|w| w.generation == generation);
                        if !was_current {
                            continue;
                        }
                        guard.current = None;
                        crashes += 1;
                        if crashes > 1 {
                            notify_host(
                                &guard,
                                "error",
                                "Santaro's router crashed twice in a row; the launcher is stopping. Fix the error in the Santaro log, then reconnect the MCP server.",
                            );
                            std::process::exit(1);
                        }
                        drop(guard);
                        log(&format!("router {generation} exited; restarting it"));
                        let next = generation + 1000;
                        // In its own task: the handshake reply arrives through this very loop.
                        let (state, worker, events_tx, handshakes) = (
                            state.clone(),
                            worker.clone(),
                            events_tx.clone(),
                            handshakes.clone(),
                        );
                        tokio::spawn(async move {
                            match start_router(&state, &worker, next, &events_tx, &handshakes).await
                            {
                                Ok(router) => state.lock().await.current = Some(router),
                                Err(error) => {
                                    let guard = state.lock().await;
                                    notify_host(
                                        &guard,
                                        "error",
                                        &format!(
                                            "Santaro's router exited and could not be restarted: {error:#}"
                                        ),
                                    );
                                    std::process::exit(1);
                                }
                            }
                        });
                    }
                }
            }
        });
    }

    // Build watcher: swap in each new router build.
    {
        let state = state.clone();
        let handshakes = handshakes.clone();
        let worker = worker.clone();
        let events_tx = events_tx.clone();
        tokio::spawn(async move {
            let mut running = stamp(&worker);
            let mut generation = 0u64;
            loop {
                tokio::time::sleep(POLL).await;
                let seen = stamp(&worker);
                if seen.is_none() || seen == running {
                    continue;
                }
                tokio::time::sleep(SETTLE).await;
                if stamp(&worker) != seen {
                    continue; // still being written
                }
                running = seen;
                generation += 1;
                log(&format!(
                    "new santaro-router build found; starting router {generation}"
                ));
                match start_router(&state, &worker, generation, &events_tx, &handshakes).await {
                    Ok(router) => {
                        let mut guard = state.lock().await;
                        if let Some(old) = guard.current.replace(router) {
                            guard.draining.push(old);
                        }
                        let changed =
                            json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"});
                        let _ = guard.out.send(changed.to_string());
                        notify_host(
                            &guard,
                            "info",
                            &format!("Santaro reloaded a new build (router {generation})."),
                        );
                        drop(guard);
                        retire_idle(&state).await;
                    }
                    Err(error) => {
                        let guard = state.lock().await;
                        notify_host(
                            &guard,
                            "error",
                            &format!(
                                "Santaro found a new build but it failed to start, so the previous build keeps running: {error:#}"
                            ),
                        );
                    }
                }
            }
        });
    }

    // Host → router.
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            log(&format!("host wrote a non-JSON line: {line}"));
            continue;
        };
        let mut guard = state.lock().await;
        let method = message.get("method").and_then(Value::as_str);
        if method == Some("initialize") {
            guard.initialize = Some(message.clone());
        } else if method == Some("notifications/initialized") {
            guard.initialized = Some(message.clone());
        }
        // Pick the router: replies and cancellations go to whoever owns the id.
        let owner = if is_response(&message) {
            id_key(&message).and_then(|key| guard.routes.router_requests.remove(&key))
        } else if method == Some("notifications/cancelled") {
            message
                .pointer("/params/requestId")
                .map(Value::to_string)
                .and_then(|key| guard.routes.host_requests.get(&key).copied())
        } else {
            None
        };
        let current = guard.current.as_ref().map(|w| w.generation);
        let target = owner.or(current);
        if is_request(&message)
            && let (Some(key), Some(target)) = (id_key(&message), target)
        {
            guard.routes.host_requests.insert(key, target);
        }
        let State {
            current, draining, ..
        } = &mut *guard;
        let router = current
            .iter_mut()
            .chain(draining.iter_mut())
            .find(|w| Some(w.generation) == target);
        match router {
            Some(router) => {
                if let Err(error) = send(&mut router.stdin, &message).await {
                    log(&format!(
                        "could not write to router {}: {error}",
                        router.generation
                    ));
                }
            }
            None if is_request(&message) => {
                let error = json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32603,"message":"Santaro's router is restarting; retry in a few seconds."}});
                let _ = guard.out.send(error.to_string());
            }
            None => {}
        }
    }
    // Host closed stdin: shut the routers down with it.
    let mut guard = state.lock().await;
    if let Some(mut router) = guard.current.take() {
        let _ = router.child.start_kill();
    }
    for mut router in guard.draining.drain(..) {
        let _ = router.child.start_kill();
    }
    Ok(())
}
