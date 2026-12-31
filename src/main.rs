mod accounts;
mod agents;
mod baton_app;
mod bridge;
mod claims;
mod classifier;
mod config;
mod db;
mod defaults;
mod digest;
mod discovery;
mod evidence;
mod flow;
mod hosts;
mod keegan;
mod local;
mod locate;
mod models;
mod observed;
mod plan;
mod relay;
mod report;
mod router;
mod runner;
mod token_usage;
mod version;
mod workspace;

use config::{Backend, Config};
use rmcp::{
    ErrorData, ServerHandler, ServiceExt,
    handler::server::wrapper::Parameters,
    model::{
        CallToolResult, GetPromptResult, Implementation, ListResourcesResult,
        PaginatedRequestParams, ProgressNotificationParam, PromptMessage,
        ReadResourceRequestParams, ReadResourceResponse, ReadResourceResult, Role,
        ServerCapabilities, ServerConfig,
    },
    prompt, prompt_handler, prompt_router,
    schemars::{self, JsonSchema},
    service::{RequestContext, RoleServer},
    tool, tool_handler, tool_router,
};
use router::{ResetWindow, RouteRequest, Router, Start};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct Server {
    router: Arc<Router>,
    baton: Arc<baton_app::Baton>,
    orchestration_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StatusRequest {
    task_id: String,
    #[schemars(
        description = "Include raw stdout/stderr tails. Large; only for debugging a digest that says too little."
    )]
    #[serde(default)]
    verbose: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CancelRequest {
    task_id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct WaitRequest {
    #[schemars(description = "Tasks to watch (route_task or async run_local IDs).")]
    task_ids: Vec<String>,
    #[schemars(
        description = "Return only once every task has finished. Default: return when any one finishes."
    )]
    #[serde(default)]
    all: bool,
    #[schemars(description = "Longest wait in seconds, 10 to 540. Default 300.")]
    timeout_seconds: Option<u64>,
}

const LIVE: [&str; 2] = ["running", "queued"];

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ClaimsRequest {
    #[schemars(description = "How many recent claim events to include, 0 to 200. Default 30.")]
    events: Option<u32>,
}

#[derive(Deserialize, JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum IntegrateMode {
    #[schemars(
        description = "Try the saved patch again; it merges only if it now applies cleanly."
    )]
    Retry,
    #[schemars(
        description = "Merge it with git's three-way merge, leaving conflict markers to resolve by hand."
    )]
    ThreeWay,
    #[schemars(description = "Drop the run's changes and its worktree.")]
    Discard,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct IntegrateRequest {
    #[schemars(description = "A task whose status is `conflict`.")]
    task_id: String,
    mode: IntegrateMode,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ToggleRequest {
    enabled: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CalibrationRequest {
    model: Backend,
    #[schemars(description = "Observed percentage currently used, from 0 to 100.")]
    five_hour_pct: Option<f64>,
    #[schemars(description = "Observed percentage currently used, from 0 to 100.")]
    weekly_pct: Option<f64>,
    #[schemars(
        description = "Clear the named window (or both) before applying supplied percentages."
    )]
    reset_window: Option<ResetWindow>,
}

#[tool_router]
impl Server {
    #[tool(
        description = "Delegate a task. For code changes declare files and pass verify (a trusted test command). Edits require changed files. Set read_only=true for a question or review. preferred_model=\"ollama\" pins the native local editor without cloud failover. The legacy name opencode also works. Use async_mode and wait_for_tasks for long work. Check isError and status before continuing."
    )]
    async fn route_task(
        &self,
        Parameters(mut request): Parameters<RouteRequest>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        if request.prompt.trim().is_empty() || request.prompt.contains('\0') {
            return Err(invalid("prompt must be nonempty and contain no NUL"));
        }
        if !request.working_dir.is_absolute() || !request.working_dir.is_dir() {
            return Err(invalid(
                "working_dir must be an absolute path to an existing directory",
            ));
        }
        if let Some(name) = &request.model_name {
            runner::validate_model_name(name).map_err(invalid)?;
        }
        self.check_baton(request.baton.get_or_insert_with(Default::default))?;
        let start = match self.router.start(request).await {
            Ok(start) => start,
            Err(err) => return value(json!({"status":"failed","reason": format!("{err:#}")})),
        };
        let job = match start {
            Start::Accepted(job) => *job,
            Start::Confirmation(confirmation) => {
                return value(json!({
                    "status": "confirmation_required", "confirmation": confirmation,
                }));
            }
            Start::Disabled => return value(json!({ "status": "disabled" })),
            Start::Unavailable(reason) => {
                return value(json!({ "status": "unavailable", "reason": reason }));
            }
        };

        let id = job.id.clone();
        let router = self.router.clone();
        let token = context.meta.get_progress_token();
        let (sender, mut receiver) = watch::channel(None);

        if job.background {
            tokio::spawn(async move {
                if let Err(error) = router.run(job, sender, CancellationToken::new()).await {
                    tracing::error!(%error, "Background task failed to persist its result");
                }
            });
            if let Some(token) = token {
                let p = ProgressNotificationParam::new(token, 1.0)
                    .with_message(format!("Accepted {id}. Poll get_task_status for updates."));
                let _ =
                    tokio::time::timeout(Duration::from_secs(1), context.peer.notify_progress(p))
                        .await;
            }
            return value(json!({ "status": "accepted", "task_id": id }));
        }

        let cancel = context.ct.clone();
        let mut task = tokio::spawn(async move { router.run(job, sender, cancel).await });
        let Some(token) = token else {
            return value(task.await.map_err(internal)?.map_err(internal)?);
        };
        let mut progress = 0.0;
        let mut watching = true;
        loop {
            tokio::select! {
                result = &mut task => return value(result.map_err(internal)?.map_err(internal)?),
                update = receiver.changed(), if watching => {
                    watching = update.is_ok();
                    let latest = receiver.borrow_and_update().clone();
                    if let Some(latest) = latest.filter(|_| watching) {
                        progress += 1.0;
                        let p = ProgressNotificationParam::new(token.clone(), progress)
                            .with_message(format!(
                                "{id}: {} running, {} output bytes received",
                                latest.model.name(), latest.output_bytes,
                            ));
                        let _ = tokio::time::timeout(Duration::from_secs(1), context.peer.notify_progress(p)).await;
                    }
                }
            }
        }
    }

    #[tool(
        description = "Run shell commands (tests, builds, docker, servers, HTTP checks, git status) in a working directory through the local model. The orchestrator must use this instead of running any command itself. Give a goal and, when known, the exact commands; long-running servers go in background_commands. Returns a short summary and output tails. For native Ollama edits supply files (writable paths), optional reads and verify instead of commands. Edit mode returns a route_task result."
    )]
    async fn run_local(
        &self,
        Parameters(mut request): Parameters<local::LocalRequest>,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        if request.goal.trim().is_empty() || request.goal.contains('\0') {
            return Err(invalid("goal must be nonempty and contain no NUL"));
        }
        if self.router.restricted && request.files.is_empty() {
            return Err(invalid(
                "This worker may not run commands; list them for the orchestrator instead",
            ));
        }
        if !request.working_dir.is_absolute() || !request.working_dir.is_dir() {
            return Err(invalid(
                "working_dir must be an absolute path to an existing directory",
            ));
        }
        if !request.files.is_empty() {
            if !request.commands.is_empty()
                || !request.background_commands.is_empty()
                || request.max_steps.is_some()
            {
                return Err(invalid(
                    "Use verify with files. commands, background_commands and max_steps are for shell mode.",
                ));
            }
            return self
                .route_task(
                    Parameters(RouteRequest {
                        prompt: request.goal,
                        working_dir: request.working_dir,
                        task_hint: None,
                        preferred_model: Some(Backend::Ollama),
                        no_failover: true,
                        model_name: request.model,
                        force_override: false,
                        async_mode: request.async_mode,
                        baton: request.baton,
                        files: request.files,
                        reads: request.reads,
                        intents: vec![],
                        read_only: false,
                        verify: request.verify,
                    }),
                    context,
                )
                .await;
        }
        if !request.reads.is_empty() || request.verify.is_some() {
            return Err(invalid("File editing requires files"));
        }
        if request.commands.len() + request.background_commands.len() > 40 {
            return Err(invalid("At most 40 commands per run_local call"));
        }
        let baton = request.baton.get_or_insert_with(Default::default);
        self.check_baton(baton)?;
        if baton.depends_on.is_empty()
            && let Some(orchestrator) = baton.orchestrator_id.clone()
        {
            baton.depends_on = self.router.take_unverified(&orchestrator);
            baton.depends_on.truncate(32);
        }
        let router = self.router.clone();
        let (task_id, attempt) = runner(&router).begin(&request).map_err(internal)?;
        if request.async_mode {
            let id = task_id.clone();
            let cancel = CancellationToken::new();
            router.track(&id, &cancel);
            tokio::spawn(async move {
                let id = task_id.clone();
                let local = runner(&router);
                tokio::select! {
                    result = local.run(task_id, attempt, request) => {
                        if let Err(error) = result {
                            tracing::error!(%error, "Background local run failed");
                        }
                    }
                    () = cancel.cancelled() => {
                        if let Err(error) = router.db.abandon(&id, "Request cancelled") {
                            tracing::error!(%error, "Could not record the cancelled local run");
                        }
                    }
                }
                router.untrack(&id);
            });
            return value(json!({ "status": "accepted", "task_id": id }));
        }
        value(
            runner(&router)
                .run(task_id, attempt, request)
                .await
                .map_err(internal)?,
        )
    }

    #[tool(
        description = "List the local models this machine can run: Ollama models, models on loopback OpenAI-compatible servers (Magnitude and other opencode providers), and loose .gguf files no server offers yet (with how to import them). Also checks the configured classifier and run_local models; errors lists any source that could not be read."
    )]
    async fn list_models(&self) -> Result<CallToolResult, ErrorData> {
        let config = self.router.config();
        let inventory = models::discover(config).await;
        let check =
            |model: &str, setting: &str| match models::require_ollama(&inventory, model, setting) {
                Ok(()) => json!({ "model": model, "ok": true }),
                Err(error) => json!({ "model": model, "ok": false, "error": format!("{error:#}") }),
            };
        let classifier = config
            .classifier
            .enabled
            .then(|| check(&config.classifier.model, "[classifier].model"));
        let local = config
            .local
            .enabled
            .then(|| check(&config.local.model, "[local].model"));
        let mut backends = serde_json::Map::new();
        for backend in config
            .models()
            .into_iter()
            .filter(|b| *b != Backend::Ollama)
        {
            backends.insert(
                backend.name().into(),
                match self.router.rescan(backend) {
                    Ok(path) => json!({"binary":path}),
                    Err(reason) => json!({"error":reason}),
                },
            );
        }
        value(json!({
            "backends":backends,
            "models": inventory.models,
            "errors": inventory.errors,
            "configured": { "classifier": classifier, "run_local": local, "config_file": config.source },
        }))
    }

    #[tool(
        description = "Read a task's state as a short digest: status, the worker's final answer (trimmed), its latest activity, and recent errors. Prefer wait_for_tasks for waiting."
    )]
    async fn get_task_status(
        &self,
        Parameters(request): Parameters<StatusRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        match self.router.db.status(&request.task_id).map_err(internal)? {
            Some(task) if request.verbose => value(task),
            Some(task) => value(digest::task(&task)),
            None => value(json!({ "status": "not_found", "task_id": request.task_id })),
        }
    }

    #[tool(
        description = "Block until watched tasks finish, one hits new errors or stalls, or the timeout passes, then return short digests. A local model writes a one-line progress update for tasks still running. This costs no tokens while waiting: use it instead of polling get_task_status, and call it again while work remains."
    )]
    async fn wait_for_tasks(
        &self,
        Parameters(request): Parameters<WaitRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        if request.task_ids.is_empty() || request.task_ids.len() > 16 {
            return Err(invalid("Watch 1 to 16 task IDs"));
        }
        let limit = Duration::from_secs(request.timeout_seconds.unwrap_or(300).clamp(10, 540));
        let started = std::time::Instant::now();
        let stall = Duration::from_secs(240);
        let mut seen: std::collections::HashMap<String, (usize, u64, std::time::Instant)> =
            Default::default();
        let mut alerts = Vec::new();
        let reason;
        let digests = loop {
            let mut digests = Vec::new();
            for id in &request.task_ids {
                match self.router.db.status(id).map_err(internal)? {
                    Some(task) => digests.push(digest::task(&task)),
                    None => return value(json!({ "status": "not_found", "task_id": id })),
                }
            }
            let finished = digests
                .iter()
                .filter(|task| !LIVE.contains(&task.status.as_str()))
                .count();
            for task in digests.iter().filter(|t| LIVE.contains(&t.status.as_str())) {
                let (errors, bytes) = task
                    .latest
                    .as_ref()
                    .map(|a| (a.errors.len(), a.output_bytes))
                    .unwrap_or_default();
                let now = std::time::Instant::now();
                let entry = seen
                    .entry(task.task_id.clone())
                    .or_insert((errors, bytes, now));
                if errors > entry.0 {
                    alerts.push(format!("{} reported a new error", task.task_id));
                }
                if bytes != entry.1 {
                    entry.2 = now;
                } else if task.status == "running" && now - entry.2 >= stall {
                    alerts.push(format!(
                        "{} has produced no output for {}s",
                        task.task_id,
                        (now - entry.2).as_secs()
                    ));
                    entry.2 = now;
                }
                entry.0 = errors;
                entry.1 = bytes;
            }
            if finished == digests.len() || (!request.all && finished > 0) {
                reason = "finished";
                break digests;
            }
            if !alerts.is_empty() {
                reason = "alert";
                break digests;
            }
            if started.elapsed() >= limit {
                reason = "timeout";
                break digests;
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        };
        let mut tasks = Vec::new();
        let mut briefed = 0;
        for task in digests {
            let mut entry = serde_json::to_value(&task).map_err(internal)?;
            if reason != "finished"
                && LIVE.contains(&task.status.as_str())
                && briefed < 4
                && let Some(latest) = &task.latest
            {
                let text = format!(
                    "Latest activity: {}\nRecent errors: {}",
                    latest.last_activity.as_deref().unwrap_or("none yet"),
                    if latest.errors.is_empty() {
                        "none".into()
                    } else {
                        latest.errors.join(" | ")
                    },
                );
                if let Some(update) = local::brief(self.router.config(), &task.task_id, &text).await
                {
                    entry["update"] = json!(update);
                }
                briefed += 1;
            }
            tasks.push(entry);
        }
        value(json!({
            "returned_because": reason,
            "waited_seconds": started.elapsed().as_secs(),
            "alerts": alerts,
            "tasks": tasks,
        }))
    }

    #[tool(
        description = "Cancel a routed task or async run_local, whether queued or running. Kills the worker process. Returns the task's final digest."
    )]
    async fn cancel_task(
        &self,
        Parameters(request): Parameters<CancelRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let id = request.task_id;
        let Some(task) = self.router.db.status(&id).map_err(internal)? else {
            return value(json!({ "status": "not_found", "task_id": id }));
        };
        if !LIVE.contains(&task.status.as_str()) {
            return value(json!({ "result": "already_finished", "task": digest::task(&task) }));
        }
        let result = if self.router.cancel(&id) {
            for _ in 0..20 {
                let live = self
                    .router
                    .db
                    .status(&id)
                    .map_err(internal)?
                    .is_some_and(|t| LIVE.contains(&t.status.as_str()));
                if !live {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            "cancelled"
        } else {
            self.router
                .db
                .abandon(
                    &id,
                    "Cancelled: the router that started it had already stopped",
                )
                .map_err(internal)?;
            "cleared_stale"
        };
        let task = self.router.db.status(&id).map_err(internal)?;
        value(json!({ "result": result, "task": task.as_ref().map(digest::task) }))
    }

    #[tool(
        description = "Show each backend's five-hour and weekly usage, cooldowns, and attempt counts. A window reports the backend's own reading or a calibration; it is null with source \"unknown\" when nothing measures it. \"load\" is a local estimate used only to rank backends, never a percentage."
    )]
    async fn get_usage_report(&self) -> Result<CallToolResult, ErrorData> {
        let (enabled, models) = self.router.usage_report().map_err(internal)?;
        value(json!({ "enabled": enabled, "models": models }))
    }

    #[tool(
        description = "Record a usage percentage read off a CLI (its /usage or /status output) as the measurement for that window. It holds until the window resets or the backend reports a newer figure of its own. Use it for a backend that reports nothing, such as agy."
    )]
    async fn calibrate_usage(
        &self,
        Parameters(request): Parameters<CalibrationRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        if [request.five_hour_pct, request.weekly_pct]
            .into_iter()
            .flatten()
            .any(|pct| !pct.is_finite() || !(0.0..=100.0).contains(&pct))
        {
            return Err(invalid("Usage percentages must be between 0 and 100"));
        }
        if request.five_hour_pct.is_none()
            && request.weekly_pct.is_none()
            && request.reset_window.is_none()
        {
            return Err(invalid("Supply at least one percentage or reset_window"));
        }
        value(
            self.router
                .calibrate(
                    request.model,
                    request.five_hour_pct,
                    request.weekly_pct,
                    request.reset_window,
                )
                .map_err(internal)?,
        )
    }

    #[tool(
        description = "Show live file claims (write, read and intent leases, and which runs work in isolated worktrees) and recent claim events: grants, overlaps, merges and conflicts. Use it to plan subtasks that do not collide."
    )]
    async fn list_claims(
        &self,
        Parameters(request): Parameters<ClaimsRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        value(
            self.router
                .db
                .claims_json(request.events.unwrap_or(30).min(200))
                .map_err(internal)?,
        )
    }

    #[tool(
        description = "Recover a task whose status is `conflict` (its isolated changes no longer applied to the shared tree): retry the merge, merge three-way with conflict markers to fix, or discard the changes."
    )]
    async fn integrate_task(
        &self,
        Parameters(request): Parameters<IntegrateRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        let router = self.router.clone();
        tokio::task::spawn_blocking(move || integrate(&router, &request.task_id, request.mode))
            .await
            .map_err(internal)?
            .map_err(internal)
            .and_then(value)
    }

    #[tool(
        description = "Pause or resume new routing and automatic failover across server restarts."
    )]
    async fn toggle_router(
        &self,
        Parameters(request): Parameters<ToggleRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        self.router.toggle(request.enabled).map_err(internal)?;
        value(json!({ "enabled": request.enabled }))
    }
}

impl Server {
    fn check_baton(&self, graph: &mut router::BatonContext) -> Result<(), ErrorData> {
        if let Ok(worker) = std::env::var("SANTARO_WORKER_TASK")
            && graph.depends_on.is_empty()
        {
            graph.depends_on.push(worker);
        }
        let parent = graph
            .orchestrator_id
            .get_or_insert_with(|| self.orchestration_id.clone());
        if parent.parse::<uuid::Uuid>().is_err()
            || graph.depends_on.len() > 32
            || graph
                .depends_on
                .iter()
                .any(|id| id.parse::<uuid::Uuid>().is_err())
            || graph
                .title
                .as_ref()
                .is_some_and(|title| title.chars().count() > 120 || title.trim().is_empty())
        {
            return Err(invalid(
                "Use UUIDs for Baton links, at most 32 dependencies, and a title of 1–120 characters.",
            ));
        }
        *parent = parent
            .parse::<uuid::Uuid>()
            .expect("validated UUID")
            .to_string();
        for dependency in &mut graph.depends_on {
            *dependency = dependency
                .parse::<uuid::Uuid>()
                .expect("validated UUID")
                .to_string();
        }
        Ok(())
    }
}

#[prompt_router]
impl Server {
    #[prompt(
        name = "open_baton",
        description = "Open Baton for live sessions, notes, and handoffs."
    )]
    async fn open_baton_prompt(&self) -> GetPromptResult {
        GetPromptResult::new(vec![PromptMessage::new_text(
            Role::User,
            "Call the open_baton tool to open my Baton dashboard.",
        )])
    }

    #[prompt(description = "Use the local task router for delegated work in this conversation.")]
    async fn delegate_mode(&self) -> GetPromptResult {
        GetPromptResult::new(vec![PromptMessage::new_text(
            Role::User,
            concat!(
                "For this conversation, act strictly as an orchestrator: route all coding, research, ",
                "implementation, and review work through route_task when I give you a concrete task and ",
                "a working directory, and do none of the task work yourself. Break every task into small, ",
                "single-purpose subtasks (one file or concern each) before routing; send small or ",
                "mechanical ones to the local model (preferred_model=\"ollama\") and keep the larger ",
                "models for the parts that need them. Route one large task only when it cannot be split, ",
                "and say why. Never run shell commands, ",
                "tests, builds, servers, or HTTP checks yourself, with any tool: send every command to ",
                "run_local (a goal plus the exact commands when you know them; dev servers go in ",
                "background_commands), and read its summary. If a delegated run reports ",
                "PERMISSION_DENIED for commands, run those commands with run_local and continue. Start ",
                "independent tasks with async_mode=true, list the files each will edit in `files` ",
                "(set read_only for research), the files it only reads in `reads`, and files it may ",
                "touch later in `intents`. Santaro leases those claims and runs overlapping writers at ",
                "the same time in isolated git worktrees, merging each back when it finishes; a task ",
                "whose merge fails ends as `conflict`, which you settle with integrate_task. Check ",
                "list_claims to plan subtasks that do not collide. Workers can delegate further: up to ",
                "three layers, the last being the local Qwen model (preferred_model=\"ollama\"). Wait with ",
                "wait_for_tasks, not by polling get_task_status, and keep waiting while work remains. ",
                "Cancel tasks that stall or go wrong with cancel_task. If confirmation is required and ",
                "a spillover backend is offered, re-route to the first spillover without asking; ask me ",
                "only before force_override=true. If a task ",
                "finishes incomplete, failed, or blocked, read its failure reports (what was tried, ",
                "what failed, next steps) and do not finish it yourself: re-route the ",
                "leftover work to another backend via route_task. If no backend can complete it, ",
                "hand it to a separate Claude session when you can start one, and otherwise report ",
                "it to me with the reasons and those reports. For ",
                "each route_task, set baton.title to a short work label and baton.domain to its work ",
                "area when known. Reuse one baton.orchestrator_id UUID in this conversation. In ",
                "baton.depends_on, include the task IDs of earlier runs whose work this task uses, ",
                "reviews, or continues."
            ),
        )])
    }
}

#[tool_handler(router = (Self::tool_router() + Self::baton_router()))]
#[prompt_handler]
impl ServerHandler for Server {
    async fn list_resources(
        &self,
        request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        rmcp::handler::server::common::reject_cursor(request.as_ref())?;
        Ok(ListResourcesResult::with_all_items(vec![
            self.baton.resource(),
        ]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        if request.uri != baton_app::URI {
            return Err(ErrorData::resource_not_found(
                "Unknown Santaro resource",
                None,
            ));
        }
        Ok(ReadResourceResult::new(vec![self.baton.contents()]).into())
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_prompts()
                .enable_resources()
                .build(),
        )
        .with_server_info(
            Implementation::new("santaro-router", env!("CARGO_PKG_VERSION"))
                .with_title("Santaro Router"),
        )
        .with_instructions({
            let mut text = concat!(
                "Route work only when requested. Use delegate_mode to opt in per chat. ",
                "When orchestrating, never run commands yourself: use run_local for every shell command. ",
                "Code changes go to route_task, which can fail over to other CLIs; preferred_model=\"ollama\" keeps a change on the local model."
            )
            .to_owned();
            if let Some(warning) = version::warning() {
                text = format!("{warning}\n\n{text}");
            }
            text
        })
    }
}

fn integrate(router: &Router, id: &str, mode: IntegrateMode) -> anyhow::Result<serde_json::Value> {
    let Some(task) = router.db.status(id)? else {
        return Ok(json!({ "status": "not_found", "task_id": id }));
    };
    if task.status != "conflict" {
        return Ok(json!({ "result": "not_in_conflict", "status": task.status }));
    }
    let state = router.config().state_dir()?;
    let patch_file = state.join("patches").join(format!("{id}.patch"));
    let tree = state.join("workspaces").join(id);
    let path = &router.child_path;
    let dir = router
        .db
        .task_dir(id)?
        .ok_or_else(|| anyhow::anyhow!("task has no working directory"))?;
    let root = workspace::repo_root(std::path::Path::new(&dir), path)
        .ok_or_else(|| anyhow::anyhow!("{dir} is no longer a git repository"))?;
    let cleanup = || {
        let mut command = std::process::Command::new("git");
        command
            .args(["worktree", "remove", "--force"])
            .arg(&tree)
            .current_dir(&root)
            .env("PATH", path);
        if !command.output().is_ok_and(|out| out.status.success()) {
            let _ = std::fs::remove_dir_all(&tree);
        }
    };
    if mode == IntegrateMode::Discard {
        cleanup();
        router
            .db
            .resolve_conflict(id, "failed", Some("Conflicting changes were discarded"))?;
        router
            .db
            .claim_event(id, "integration.rejected", &[], Some("discarded"))?;
        return Ok(json!({ "result": "discarded" }));
    }
    let patch = std::fs::read(&patch_file)?;
    let _guard = router.db.lock_admission()?;
    if mode == IntegrateMode::ThreeWay {
        anyhow::ensure!(
            tree.is_dir(),
            "the run's worktree is gone; retry or discard instead"
        );
        let files = workspace::patch_files(&tree, path)?;
        let conflicted = workspace::merge_files(&root, &tree, &files, path)?;
        cleanup();
        let reason = (!conflicted.is_empty()).then(|| {
            format!(
                "Merged three-way; resolve the conflict markers in {}",
                conflicted.join(", ")
            )
        });
        router
            .db
            .resolve_conflict(id, "completed", reason.as_deref())?;
        router.db.claim_event(
            id,
            "integration.completed",
            &[],
            reason.as_deref().or(Some("three-way merge")),
        )?;
        return Ok(if conflicted.is_empty() {
            json!({ "result": "merged", "files": files })
        } else {
            json!({ "result": "merged_with_conflict_markers", "files": files, "conflicted": conflicted })
        });
    }
    match workspace::integrate(&root, &patch, false, path)? {
        workspace::Integration::Applied => {
            cleanup();
            router.db.resolve_conflict(id, "completed", None)?;
            router
                .db
                .claim_event(id, "integration.completed", &[], Some("after conflict"))?;
            Ok(json!({ "result": "merged" }))
        }
        workspace::Integration::Conflict(details) => {
            Ok(json!({ "result": "still_conflicting", "details": details }))
        }
    }
}

fn runner(router: &Router) -> local::Local<'_> {
    local::Local {
        db: &router.db,
        config: router.config(),
        child_path: &router.child_path,
        logs: router
            .config()
            .state_dir()
            .unwrap_or_default()
            .join("local-logs"),
    }
}

fn value<T: Serialize>(value: T) -> Result<CallToolResult, ErrorData> {
    let mut value = serde_json::to_value(value).map_err(internal)?;
    if let Some(warning) = version::warning()
        && let Some(object) = value.as_object_mut()
    {
        object.insert("santaro_warning".into(), json!(warning));
    }
    let failed = |item: &serde_json::Value| {
        item["status"]
            .as_str()
            .is_some_and(|s| !matches!(s, "accepted" | "running" | "queued" | "completed"))
    };
    if failed(&value)
        || value["tasks"]
            .as_array()
            .is_some_and(|tasks| tasks.iter().any(failed))
    {
        Ok(CallToolResult::structured_error(value))
    } else {
        Ok(CallToolResult::structured(value))
    }
}

fn invalid(message: &'static str) -> ErrorData {
    ErrorData::invalid_params(message, None)
}

fn internal(error: impl std::fmt::Display) -> ErrorData {
    let mut message = format!("{error:#}");
    if let Some(warning) = version::warning() {
        message.push_str("\n\n");
        message.push_str(&warning);
    }
    tracing::error!(error = %message, "Router tool failed");
    ErrorData::internal_error(message, None)
}

async fn delegate(args: &[String]) -> anyhow::Result<()> {
    let mut dir = None;
    let mut prompt_file = None;
    let mut verify = None;
    let mut model = None;
    let mut model_name = None;
    let mut standalone = false;
    let (mut files, mut reads, mut intents) = (Vec::new(), Vec::new(), Vec::new());
    let mut no_failover = false;
    let mut read_only = false;
    let mut title = None;
    let list = |value: &str| -> Vec<String> {
        value
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect()
    };
    let mut items = args.iter();
    while let Some(flag) = items.next() {
        let mut next = || {
            items
                .next()
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("{flag} needs a value"))
        };
        match flag.as_str() {
            "--dir" => dir = Some(std::path::PathBuf::from(next()?)),
            "--prompt-file" => prompt_file = Some(next()?),
            "--model" => {
                let name = next()?;
                model = Some(
                    Backend::parse(&name).ok_or_else(|| anyhow::anyhow!("unknown model {name}"))?,
                );
            }
            "--standalone" => standalone = true,
            "--model-name" => {
                let name = next()?;
                runner::validate_model_name(&name).map_err(anyhow::Error::msg)?;
                model_name = Some(name);
            }
            "--verify" => verify = Some(next()?),
            "--files" => files = list(&next()?),
            "--reads" => reads = list(&next()?),
            "--intents" => intents = list(&next()?),
            "--title" => title = Some(next()?),
            "--read-only" => read_only = true,
            "--no-failover" => no_failover = true,
            other => anyhow::bail!("unknown option {other}"),
        }
    }
    let dir = dir.ok_or_else(|| anyhow::anyhow!("--dir is required"))?;
    anyhow::ensure!(
        dir.is_absolute() && dir.is_dir(),
        "--dir must be an existing absolute directory"
    );
    let prompt = std::fs::read_to_string(
        prompt_file.ok_or_else(|| anyhow::anyhow!("--prompt-file is required"))?,
    )?;
    anyhow::ensure!(
        !prompt.trim().is_empty() && !prompt.contains('\0'),
        "the prompt file is empty"
    );
    anyhow::ensure!(
        model_name.is_none() || model.is_some(),
        "--model-name needs --model"
    );
    anyhow::ensure!(
        std::env::var_os(relay::URL_VAR).is_none() || model.is_none_or(Backend::is_local),
        "Codex relay accepts only local models"
    );
    let relayed = std::env::var_os(relay::URL_VAR).is_some()
        || std::env::var_os("SANTARO_RELAY_CHILD").is_some();
    let model = model.or_else(|| relayed.then(relayed_target));
    let subtask = relay::Subtask {
        prompt,
        model,
        model_name,
        files,
        reads,
        intents,
        read_only,
        title,
    };
    anyhow::ensure!(
        verify.is_none() || std::env::var_os(relay::URL_VAR).is_none(),
        "Verification commands must be supplied by the parent, never via the relay"
    );
    if let Some(result) = relay::forward(&subtask).await {
        print!("{}", result?);
        return Ok(());
    }
    let relay::Subtask {
        prompt,
        model,
        model_name,
        files,
        reads,
        intents,
        read_only,
        title,
    } = subtask;
    anyhow::ensure!(
        std::env::var("SANTARO_PARENT_BACKEND").as_deref() != Ok("codex")
            || std::env::var_os("SANTARO_RELAY_CHILD").is_some(),
        "Codex delegation requires the Santaro relay. Check routing.codex_relay and worker environment."
    );
    let mut config = Config::load()?;
    if standalone {
        config.routing.worker_delegation = false;
    }
    let router = Arc::new(Router::new(config)?);
    let worker = std::env::var("SANTARO_WORKER_TASK")
        .ok()
        .filter(|id| id.parse::<uuid::Uuid>().is_ok());
    let request = RouteRequest {
        prompt,
        working_dir: dir,
        task_hint: None,
        preferred_model: model,
        no_failover,
        verify,
        model_name,
        force_override: false,
        async_mode: false,
        baton: Some(router::BatonContext {
            orchestrator_id: std::env::var("SANTARO_ORCHESTRATOR_ID")
                .ok()
                .filter(|id| id.parse::<uuid::Uuid>().is_ok()),
            depends_on: worker.into_iter().collect(),
            title: title
                .filter(|t| !t.trim().is_empty())
                .map(|t| t.chars().take(120).collect()),
            domain: None,
            depth: None,
        }),
        files,
        reads,
        intents,
        read_only,
    };
    let output = match router.start(request).await? {
        Start::Accepted(job) => {
            let (sender, _receiver) = watch::channel(None);
            let status = router.run(*job, sender, CancellationToken::new()).await?;
            serde_json::to_value(digest::task(&status))?
        }
        Start::Confirmation(confirmation) => {
            json!({ "status": "confirmation_required", "confirmation": confirmation })
        }
        Start::Disabled => json!({ "status": "disabled" }),
        Start::Unavailable(reason) => json!({ "status": "unavailable", "reason": reason }),
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    anyhow::ensure!(
        output["status"] == "completed",
        "Santaro {}: {}",
        output["status"].as_str().unwrap_or("failed"),
        output["reason"].as_str().unwrap_or("see task digest")
    );
    Ok(())
}

fn relayed_target() -> Backend {
    let depth = std::env::var("SANTARO_DEPTH")
        .ok()
        .and_then(|depth| depth.parse::<u8>().ok())
        .unwrap_or(1);
    flow::Chain::from_env()
        .ok()
        .flatten()
        .and_then(|chain| {
            chain
                .target(depth, Backend::Codex)
                .map(|layer| layer.backend)
        })
        .unwrap_or(Backend::Ollama)
}

async fn plan_delegation(args: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(args.is_empty(), "usage: santaro-router plan < request.json");
    let text = std::io::read_to_string(std::io::stdin())?;
    let request: plan::Request =
        serde_json::from_str(&text).map_err(|error| anyhow::anyhow!("plan request: {error}"))?;
    let router = Router::new(Config::load()?)?;
    let chosen = plan::make(&router, request).await?;
    println!("{}", serde_json::to_string(&chosen)?);
    Ok(())
}

async fn list_agents(args: &[String]) -> anyhow::Result<()> {
    anyhow::ensure!(args.is_empty(), "usage: santaro-router models");
    let listing = agents::list(&Config::load()?).await?;
    println!("{}", serde_json::to_string(&listing)?);
    Ok(())
}

fn find_program(names: &[&str], usual: &[std::path::PathBuf]) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(usual.iter().cloned())
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| candidate.is_file())
}

fn install_hosts(args: &[String]) -> anyhow::Result<()> {
    let dry_run = args.iter().any(|a| a == "--dry-run");
    if let Some(other) = args.iter().find(|a| *a != "--dry-run") {
        anyhow::bail!("unknown option {other}; usage: santaro install-hosts [--dry-run]");
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(std::path::PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("home directory unavailable"))?;
    let appdata = std::env::var_os("APPDATA").map(std::path::PathBuf::from);
    let mut usual = vec![home.join(".local/bin"), home.join(".claude/local")];
    usual.extend(appdata.as_ref().map(|dir| dir.join("npm")));
    let env = hosts::Env {
        claude: find_program(&["claude.exe", "claude.cmd", "claude"], &usual),
        home,
        appdata,
        localappdata: std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from),
        os: hosts::Os::current(),
        exe: discovery::launcher_exe()?,
        dry_run,
    };
    for change in hosts::install_hosts(&env) {
        println!(
            "{}{:<15} {:<28} {}",
            if dry_run { "[dry run] " } else { "" },
            change.host,
            change.status,
            change.path.display()
        );
    }
    Ok(())
}

fn hand_off_to_launcher() -> Option<i32> {
    if std::env::var_os("SANTARO_LAUNCHER").is_some()
        || std::env::var_os("SANTARO_NO_LAUNCHER").is_some()
    {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let launcher = exe.with_file_name(if cfg!(windows) {
        "santaro.exe"
    } else {
        "santaro"
    });
    if !launcher.is_file() {
        return None;
    }
    let status = std::process::Command::new(&launcher)
        .args(std::env::args_os().skip(1))
        .env("SANTARO_WORKER", &exe)
        .status();
    match status {
        Ok(status) => Some(status.code().unwrap_or(1)),
        Err(error) => {
            tracing::error!(%error, launcher = %launcher.display(), "Could not start the santaro launcher");
            Some(1)
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("install-hosts") {
        return install_hosts(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("delegate") {
        return delegate(&args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("plan") {
        return plan_delegation(&args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("models") {
        return list_agents(&args[1..]).await;
    }
    if let Some(code) = hand_off_to_launcher() {
        std::process::exit(code);
    }
    let config = Config::load()?;
    let directory = config.state_dir()?;
    let router = Router::new(config)?;
    let router = Arc::new(router);
    let bridge = bridge::Bridge::start(directory, router.clone());
    let result = async {
        let baton = Arc::new(baton_app::Baton::load()?);
        let server = Server {
            router,
            baton,
            orchestration_id: std::env::var("SANTARO_ORCHESTRATOR_ID")
                .ok()
                .filter(|id| id.parse::<uuid::Uuid>().is_ok())
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        }
        .serve(rmcp::transport::stdio())
        .await?;
        tokio::select! {
            result = server.waiting() => { result?; }
            result = tokio::signal::ctrl_c() => { result?; }
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    bridge.close().await;
    result?;
    Ok(())
}
