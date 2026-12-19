use crate::{Server, internal};
use rmcp::{
    ErrorData,
    handler::server::wrapper::Parameters,
    model::{CallToolResult, ContentBlock, MetaObject, Resource, ResourceContents},
    schemars::{self, JsonSchema},
    service::{RequestContext, RoleServer},
    tool, tool_router,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{env, fs, net::Ipv4Addr, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    net::TcpStream,
    process::{Child, Command},
    sync::Mutex,
};

pub const URI: &str = "ui://santaro/baton";
const MIME: &str = "text/html;profile=mcp-app";

const MISSING_UI: &str = concat!(
    "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Baton</title>",
    "<body><h1>Baton is not installed</h1><p>Install Baton and run <code>baton start</code> once ",
    "so it registers itself, or set <code>BATON_MCP_APP_HTML</code>, then restart Santaro.</p></body></html>"
);

pub struct Baton {
    client: reqwest::Client,
    origin: String,
    port: u16,
    html: String,
    daemon: Option<BatonDaemon>,
}

struct BatonDaemon {
    port: u16,
    command: crate::discovery::Command,
    child: Mutex<Option<Child>>,
}

impl BatonDaemon {
    /// How to start Baton: `BATON_DAEMON_ENTRY` (+ `BATON_NODE`) when set, else the launch
    /// command Baton registered in the agentlink registry.
    fn load(
        port: u16,
        registered: Option<&crate::discovery::Service>,
    ) -> anyhow::Result<Option<Self>> {
        if env::var("BATON_AUTOSTART").as_deref() == Ok("0") {
            return Ok(None);
        }
        let extra: Vec<String> = env::var("BATON_AUTOSTART_ARGS")
            .ok()
            .map(|value| serde_json::from_str(&value))
            .transpose()?
            .unwrap_or_default();
        let command = match env::var_os("BATON_DAEMON_ENTRY") {
            Some(entry) => crate::discovery::Command {
                command: env::var("BATON_NODE").unwrap_or_else(|_| "node".to_owned()),
                args: vec![
                    PathBuf::from(entry).to_string_lossy().into_owned(),
                    "start".to_owned(),
                ],
                env: Default::default(),
            },
            None => match registered.and_then(|service| service.launch.clone()) {
                Some(launch) => launch,
                None => return Ok(None),
            },
        };
        let mut command = command;
        command.args.extend(extra);
        command.args.extend(["--port".to_owned(), port.to_string()]);
        Ok(Some(Self {
            port,
            command,
            child: Mutex::new(None),
        }))
    }

    async fn ensure_running(&self) -> Result<(), ErrorData> {
        let mut child = self.child.lock().await;
        let address = (Ipv4Addr::LOCALHOST, self.port);
        if TcpStream::connect(address).await.is_ok() {
            return Ok(());
        }
        let needs_start = match child.as_mut() {
            Some(process) => !matches!(process.try_wait(), Ok(None)),
            None => true,
        };
        if needs_start {
            let mut command = Command::new(&self.command.command);
            command
                .args(&self.command.args)
                .envs(&self.command.env)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(windows)]
            command.creation_flags(0x08000000); // CREATE_NO_WINDOW
            *child = Some(command.spawn().map_err(|error| {
                tracing::warn!(%error, "Baton daemon did not start");
                ErrorData::internal_error(
                    "Could not start Baton. Run `baton start` once so it registers, or set BATON_DAEMON_ENTRY.",
                    None,
                )
            })?);
        }
        for _ in 0..60 {
            if TcpStream::connect(address).await.is_ok() {
                return Ok(());
            }
            if let Some(exit) = child
                .as_mut()
                .and_then(|process| process.try_wait().ok().flatten())
            {
                tracing::warn!(%exit, "Baton daemon exited while starting");
                *child = None;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        Err(ErrorData::internal_error(
            "Baton did not become ready. Check the daemon log and its startup settings.",
            None,
        ))
    }
}

impl Baton {
    pub fn load() -> anyhow::Result<Self> {
        let registered = crate::discovery::read("baton");
        let port = match env::var("BATON_PORT") {
            Ok(value) => value.parse::<u16>()?,
            Err(_) => registered
                .as_ref()
                .and_then(|service| service.http.as_ref())
                .and_then(|http| {
                    http.url
                        .rsplit(':')
                        .next()?
                        .trim_end_matches('/')
                        .parse()
                        .ok()
                })
                .unwrap_or(7777),
        };
        let bundle = env::var_os("BATON_MCP_APP_HTML")
            .map(PathBuf::from)
            .or_else(|| {
                registered
                    .as_ref()?
                    .info
                    .get("mcpAppHtml")?
                    .as_str()
                    .map(PathBuf::from)
            });
        let html = bundle
            .and_then(|bundle| {
                fs::read_to_string(&bundle)
                    .inspect_err(|error| tracing::debug!(?bundle, %error, "Baton MCP App bundle unavailable"))
                    .ok()
            })
            .unwrap_or_else(|| MISSING_UI.to_owned());
        Ok(Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(95))
                .build()?,
            origin: format!("http://127.0.0.1:{port}"),
            port,
            html,
            daemon: BatonDaemon::load(port, registered.as_ref())?,
        })
    }

    /// Opens Baton's sidebar for hosts that cannot render the MCP App: starts the daemon if
    /// needed, then launches Baton's desktop window or the OS URL opener. Returns what happened.
    pub async fn open_outside_app(&self) -> Result<String, String> {
        let os = crate::hosts::Os::current();
        if let Some(daemon) = &self.daemon {
            daemon
                .ensure_running()
                .await
                .map_err(|e| e.message.to_string())?;
        } else if TcpStream::connect((Ipv4Addr::LOCALHOST, self.port))
            .await
            .is_err()
        {
            return Err(format!(
                "Baton is not running on port {} and autostart is unavailable. Run `baton start`.",
                self.port
            ));
        }
        let url = format!("{}/?sidebar", self.origin);
        // Test hook: `SANTARO_URL_OPENER=record:<file>` appends the URL to a file instead of
        // launching anything, so tests never open a real window or browser.
        if let Some(file) = env::var("SANTARO_URL_OPENER")
            .ok()
            .and_then(|v| v.strip_prefix("record:").map(PathBuf::from))
        {
            use std::io::Write;
            return fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file)
                .and_then(|mut f| writeln!(f, "{url}"))
                .map(|()| format!("Opened the Baton sidebar at {url}."))
                .map_err(|e| format!("recording opener failed: {e}"));
        }
        let desktop = crate::discovery::read("baton").and_then(|service| service.desktop);
        if let Some(desktop) = desktop {
            let launch = crate::hosts::desktop_invocation(&desktop.command, &desktop.args, &url);
            match crate::hosts::spawn_detached(&launch, os) {
                Ok(()) => return Ok(format!("Opened the Baton desktop sidebar at {url}.")),
                Err(error) => {
                    tracing::warn!(%error, "Baton desktop launcher failed; using the OS opener")
                }
            }
        }
        let launch = crate::hosts::opener(os, &url).map_err(|e| format!("{e:#}"))?;
        match crate::hosts::spawn_detached(&launch, os) {
            Ok(()) => Ok(format!(
                "Opened the Baton sidebar in the default browser at {url}."
            )),
            Err(error) => Err(format!(
                "Baton is running but the browser could not be opened ({error:#}). Open {url} manually."
            )),
        }
    }

    pub fn resource(&self) -> Resource {
        Resource::new(URI, "baton")
            .with_title("Baton")
            .with_description("Live sessions, sticky notes, and handoffs")
            .with_mime_type(MIME)
            .with_size(self.html.len() as u64)
            .with_meta(resource_meta())
    }

    pub fn contents(&self) -> ResourceContents {
        ResourceContents::text(self.html.clone(), URI)
            .with_mime_type(MIME)
            .with_meta(resource_meta())
    }

    async fn state(&self, cursor: Cursor) -> Result<Value, ErrorData> {
        let mut request = self
            .client
            .get(format!("{}/mcp-app/state", self.origin))
            .query(&[("after", cursor.after.unwrap_or_default().to_string())])
            .timeout(Duration::from_secs(8));
        if let Some(epoch) = cursor.epoch {
            request = request.query(&[("epoch", epoch)]);
        }
        self.send(request, true).await
    }

    async fn action(&self, command: Value) -> Result<CallToolResult, ErrorData> {
        let request = self
            .client
            .post(format!("{}/mcp-app/action", self.origin))
            .json(&command);
        Ok(result(self.send(request, false).await?))
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
        start_if_missing: bool,
    ) -> Result<Value, ErrorData> {
        let request = request.header("x-baton-mcp-app", "1");
        let response = if let Some(daemon) = self.daemon.as_ref().filter(|_| start_if_missing) {
            let first = request
                .try_clone()
                .expect("Baton state is a GET request")
                .send()
                .await;
            if first.as_ref().is_err_and(reqwest::Error::is_connect) {
                daemon.ensure_running().await?;
                request.send().await
            } else {
                first
            }
        } else {
            request.send().await
        }
        .map_err(|error| {
            tracing::debug!(%error, "Could not contact Baton");
            ErrorData::internal_error(
                "Could not reach Baton. Start the local daemon and check BATON_PORT.",
                None,
            )
        })?;
        let status = response.status().as_u16();
        let body = if status == 204 {
            Value::Null
        } else {
            response.json::<Value>().await.unwrap_or_else(|_| json!({
                "error": "Baton returned an unexpected response. Rebuild and restart the daemon."
            }))
        };
        Ok(json!({ "status": status, "body": body }))
    }
}

fn resource_meta() -> MetaObject {
    metadata(
        json!({ "preferredDisplayMode": "fullscreen", "prefersBorder": false, "csp": {
            "connectDomains": [], "resourceDomains": [], "frameDomains": [], "baseUriDomains": []
        }}),
    )
}

fn metadata(ui: Value) -> MetaObject {
    MetaObject([("ui".to_owned(), ui)].into_iter().collect())
}

fn result(data: Value) -> CallToolResult {
    // Keep the live payload in structuredContent and avoid duplicating it as text.
    let mut result = CallToolResult::success(vec![ContentBlock::text("Baton response")]);
    result.structured_content = Some(data);
    result
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Cursor {
    epoch: Option<String>,
    after: Option<u64>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum SessionAction {
    Delegate,
    History,
    Move,
    Domain,
    LocalDomain,
    RemoveSession,
    AgentSelection,
    /// A whitelisted local daemon route (Files map, shared compute, vault).
    Local,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SyncRequest {
    epoch: Option<String>,
    after: Option<u64>,
    action: Option<SessionAction>,
    id: Option<String>,
    body: Option<Value>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PublishRequest {
    id: String,
    x: f64,
    y: f64,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum NoteAction {
    AddNote,
    EditNote,
    RemoveNote,
    BlobRead,
    BlobUpload,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NoteRequest {
    action: NoteAction,
    id: Option<String>,
    body: Option<Value>,
    #[serde(default)]
    personal: bool,
}

#[derive(Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum HandoffAction {
    Draft,
    Send,
    Review,
    Accept,
    Decline,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct HandoffRequest {
    action: HandoffAction,
    id: Option<String>,
    body: Option<Value>,
}

#[tool_router(router = baton_tools)]
impl Server {
    #[tool(description = "Open the interactive Baton dashboard for live sessions, notes, and handoffs.",
        meta = metadata(json!({
            "resourceUri": URI,
            "visibility": ["model"],
            "openai/ui": { "entrypoints": [{ "type": "global" }, { "type": "thread" }] }
        })))]
    async fn open_baton(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, ErrorData> {
        let ui_capable = context.peer.peer_info().is_some_and(|info| {
            serde_json::to_value(&info.capabilities)
                .is_ok_and(|capabilities| crate::hosts::supports_apps(&capabilities))
        });
        if !ui_capable {
            return Ok(match self.baton.open_outside_app().await {
                Ok(message) => CallToolResult::success(vec![ContentBlock::text(message)]),
                Err(message) => CallToolResult::error(vec![ContentBlock::text(format!(
                    "Could not open Baton: {message}"
                ))]),
            });
        }
        let snapshot = self
            .baton_snapshot(Cursor::default())
            .await
            .unwrap_or_else(|error| json!({ "status": 503, "body": { "error": error.message } }));
        let mut result = CallToolResult::success(vec![ContentBlock::text(
            "Opened Baton. Session contents and handoffs are shown in the app.",
        )]);
        // The launcher is model-visible. Keep personal logs in UI-only metadata.
        result.meta = Some(MetaObject(
            [
                ("ui".to_owned(), json!({ "resourceUri": URI })),
                ("batonSnapshot".to_owned(), snapshot),
            ]
            .into_iter()
            .collect(),
        ));
        Ok(result)
    }

    #[tool(description = "Sync the Baton snapshot, read a local run, or update the team canvas.",
        meta = metadata(json!({ "visibility": ["app"] })))]
    async fn baton_sync_state(
        &self,
        Parameters(request): Parameters<SyncRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        if let Some(action) = request.action {
            return self
                .baton
                .action(json!({
                    "action": action, "id": request.id, "body": request.body,
                }))
                .await;
        }
        Ok(result(
            self.baton_snapshot(Cursor {
                epoch: request.epoch,
                after: request.after,
            })
            .await?,
        ))
    }

    #[tool(description = "Publish a local session to the Team Sessions canvas.",
        meta = metadata(json!({ "visibility": ["app"] })))]
    async fn baton_publish_session(
        &self,
        Parameters(request): Parameters<PublishRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        self.baton
            .action(json!({
                "action": "publish", "id": request.id, "body": { "x": request.x, "y": request.y },
            }))
            .await
    }

    #[tool(description = "Create, edit, or delete a sticky note in Baton.",
        meta = metadata(json!({ "visibility": ["app"] })))]
    async fn baton_add_note(
        &self,
        Parameters(request): Parameters<NoteRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        self.baton.action(json!({
            "action": request.action, "id": request.id, "body": request.body, "personal": request.personal,
        })).await
    }

    #[tool(description = "Draft, send, review, accept, or decline a Baton handoff.",
        meta = metadata(json!({ "visibility": ["app"] })))]
    async fn baton_handoff_action(
        &self,
        Parameters(request): Parameters<HandoffRequest>,
    ) -> Result<CallToolResult, ErrorData> {
        self.baton
            .action(json!({
                "action": request.action, "id": request.id, "body": request.body,
            }))
            .await
    }
}

impl Server {
    pub(super) fn baton_router() -> rmcp::handler::server::router::tool::ToolRouter<Self> {
        Self::baton_tools()
    }

    async fn baton_snapshot(&self, cursor: Cursor) -> Result<Value, ErrorData> {
        let mut response = self.baton.state(cursor).await?;
        if response["status"] == 200 {
            response["body"]["usage"] = self.router.baton_usage().map_err(internal)?;
        }
        Ok(response)
    }
}
