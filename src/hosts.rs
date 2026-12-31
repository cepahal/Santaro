#![allow(dead_code)]

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

const UI_KEYS: [&str; 2] = ["io.modelcontextprotocol/ui", "modelcontextprotocol.io/ui"];
const APP_MIME: &str = "text/html;profile=mcp-app";

pub fn supports_apps(capabilities: &Value) -> bool {
    ["extensions", "experimental"].iter().any(|section| {
        UI_KEYS.iter().any(|key| {
            let Some(entry) = capabilities.get(section).and_then(|s| s.get(key)) else {
                return false;
            };
            if !(entry.is_object() || entry.as_bool() == Some(true)) {
                return false;
            }
            match entry.get("mimeTypes").and_then(Value::as_array) {
                Some(types) if !types.is_empty() => {
                    types.iter().any(|t| t.as_str() == Some(APP_MIME))
                }
                _ => true,
            }
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Windows,
    Mac,
    Linux,
}

impl Os {
    pub fn current() -> Self {
        if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::Mac
        } else {
            Os::Linux
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
}

fn cmd_escape(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for c in url.chars() {
        if "&|<>^()%!".contains(c) {
            out.push('^');
        }
        out.push(c);
    }
    out
}

pub fn opener(os: Os, url: &str) -> Result<Invocation> {
    if url.is_empty()
        || url
            .chars()
            .any(|c| c.is_whitespace() || c == '"' || c.is_control())
    {
        bail!("refusing to open an unsafe URL");
    }
    Ok(match os {
        Os::Windows => Invocation {
            program: "cmd".into(),
            args: vec!["/c".into(), "start".into(), "\"\"".into(), cmd_escape(url)],
        },
        Os::Mac => Invocation {
            program: "open".into(),
            args: vec![url.into()],
        },
        Os::Linux => Invocation {
            program: "xdg-open".into(),
            args: vec![url.into()],
        },
    })
}

pub fn desktop_invocation(command: &str, args: &[String], url: &str) -> Invocation {
    let mut args = args.to_vec();
    args.extend(["--sidebar".to_owned(), url.to_owned()]);
    Invocation {
        program: command.to_owned(),
        args,
    }
}

pub fn spawn_detached(invocation: &Invocation, os: Os) -> Result<()> {
    use std::process::{Command, Stdio};
    let mut command = Command::new(&invocation.program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if os == Os::Windows && invocation.program == "cmd" {
            for arg in &invocation.args {
                command.raw_arg(arg);
            }
        } else {
            command.args(&invocation.args);
        }
        command.creation_flags(0x0800_0000 | 0x0000_0200);
    }
    #[cfg(not(windows))]
    {
        let _ = os;
        command.args(&invocation.args);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("could not run `{}`", invocation.program))?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

const MARK_START: &str = "<!-- santaro:build-with-baton:start -->";
const MARK_END: &str = "<!-- santaro:build-with-baton:end -->";

const BODY: &str = "\
When the user asks to build, work, or continue \"with Baton\" (or \"using Baton\"):

1. Call Santaro's `open_baton` tool first. It opens the Baton sidebar (as an app where the host \
renders one, otherwise as a window or browser tab) and starts the Baton daemon if needed. Report \
what it says it opened.
2. Delegate the work through Santaro instead of doing it directly: use `route_task` for coding \
tasks and `run_local` for shell commands. Do not run commands yourself.
   Break the work into small, single-purpose subtasks (one file or concern each) and route each \
separately, sending small or mechanical ones to the local model (`preferred_model: \"ollama\"`). \
Route one large task only when it cannot be split, and say why.
   `route_task` can fail over to other CLIs when a backend hits a quota limit or leaves work \
unfinished; `preferred_model: \"ollama\"` keeps a change on the local model. `run_local` is only \
for shell commands. If agy does not finish, Santaro hands the task back: re-split it between \
`ollama` and `claude`.
3. Label every run with the `baton` field: set `baton.title` to a short work label, \
`baton.domain` to the work area when known, reuse one `baton.orchestrator_id` UUID for the whole \
conversation, and list in `baton.depends_on` the task IDs of earlier runs this one builds on.
4. Use `wait_for_tasks` and `get_task_status` to follow the runs, and summarize results for the user.

If `open_baton` reports an error, tell the user and continue with step 2 anyway.
";

const DESCRIPTION: &str = "Use when the user says to build or work \"with Baton\": open the Baton sidebar through Santaro, then delegate with route_task and run_local, labelling runs with the baton field.";

fn yaml_quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
}

fn skill_md() -> String {
    format!(
        "---\nname: build-with-baton\ndescription: {}\n---\n\n# Build with Baton\n\n{BODY}",
        yaml_quoted(DESCRIPTION)
    )
}

pub fn claude_skill() -> String {
    skill_md()
}

pub fn codex_skill() -> String {
    skill_md()
}

pub fn cursor_rule() -> String {
    format!(
        "---\ndescription: {}\nalwaysApply: false\n---\n\n# Build with Baton\n\n{BODY}",
        yaml_quoted(DESCRIPTION)
    )
}

fn agents_block() -> String {
    format!("{MARK_START}\n## Build with Baton\n\n{BODY}{MARK_END}\n")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub host: &'static str,
    pub path: PathBuf,
    pub status: String,
}

pub struct Env {
    pub home: PathBuf,
    pub appdata: Option<PathBuf>,
    pub localappdata: Option<PathBuf>,
    pub os: Os,
    pub exe: PathBuf,
    pub dry_run: bool,
    pub claude: Option<PathBuf>,
}

impl Env {
    fn claude_desktop_configs(&self) -> Vec<PathBuf> {
        let dirs = match self.os {
            Os::Windows => self.windows_claude_dirs(),
            Os::Mac => vec![self.home.join("Library/Application Support/Claude")],
            Os::Linux => vec![self.home.join(".config/Claude")],
        };
        dirs.into_iter()
            .map(|dir| dir.join("claude_desktop_config.json"))
            .collect()
    }

    fn windows_claude_dirs(&self) -> Vec<PathBuf> {
        let packaged: Vec<PathBuf> = self
            .localappdata
            .iter()
            .flat_map(|local| fs::read_dir(local.join("Claude-Data")))
            .flatten()
            .flatten()
            .filter(|entry| {
                let name = entry.file_name().to_string_lossy().to_lowercase();
                name.starts_with("claude") && entry.path().is_dir()
            })
            .map(|entry| entry.path())
            .collect();
        if !packaged.is_empty() {
            return packaged;
        }
        let roaming = self
            .appdata
            .clone()
            .unwrap_or_else(|| self.home.join("AppData").join("Roaming"));
        vec![roaming.join("Claude")]
    }
}

const BACKUP_INFIX: &str = ".santaro-bak-";
const KEEP_BACKUPS: usize = 3;

fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(data)?;
    Ok(())
}

fn backup(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!("{BACKUP_INFIX}{stamp}"));
    let target = path.with_file_name(name);
    let data = fs::read(path).with_context(|| format!("backing up {}", path.display()))?;
    write_private(&target, &data).with_context(|| format!("backing up {}", path.display()))?;
    prune_backups(path);
    Ok(())
}

fn prune_backups(path: &Path) {
    let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
        return;
    };
    let prefix = format!("{}{BACKUP_INFIX}", name.to_string_lossy());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut backups: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name().to_string_lossy().into_owned();
            let stamp = file.strip_prefix(&prefix)?.parse().ok()?;
            Some((stamp, entry.path()))
        })
        .collect();
    backups.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (_, old) in backups.into_iter().skip(KEEP_BACKUPS) {
        let _ = fs::remove_file(old);
    }
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let parent = path.parent().context("path has no parent")?;
    fs::create_dir_all(parent)?;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".santaro-tmp-{}", std::process::id()));
    let temporary = parent.join(name);
    fs::write(&temporary, text)?;
    if let Ok(meta) = fs::metadata(path) {
        let _ = fs::set_permissions(&temporary, meta.permissions());
    }
    fs::rename(&temporary, path)?;
    Ok(())
}

fn put(env: &Env, host: &'static str, path: PathBuf, next: &str) -> Result<Change> {
    let current = fs::read_to_string(&path).ok();
    let status = match &current {
        Some(text) if text == next => "unchanged",
        Some(_) => "updated",
        None => "created",
    };
    if status != "unchanged" && !env.dry_run {
        backup(&path)?;
        write_atomic(&path, next)?;
    }
    Ok(Change {
        host,
        path,
        status: status.into(),
    })
}

pub fn with_block(existing: &str, block: &str) -> String {
    if let (Some(start), Some(end)) = (existing.find(MARK_START), existing.find(MARK_END))
        && start < end
    {
        let end = end + MARK_END.len();
        let tail = existing[end..]
            .strip_prefix('\n')
            .unwrap_or(&existing[end..]);
        return format!("{}{}{}", &existing[..start], block, tail);
    }
    let mut out = existing.to_owned();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(block);
    out
}

fn entry(env: &Env) -> Value {
    let mut entry = Map::new();
    entry.insert("command".into(), json!(env.exe.to_string_lossy()));
    entry.insert("args".into(), json!([]));
    Value::Object(entry)
}

fn is_santaro(name: &str) -> bool {
    name.eq_ignore_ascii_case("santaro")
}

fn lists_santaro(path: &Path) -> bool {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|root| {
            Some(
                root.get("mcpServers")?
                    .as_object()?
                    .keys()
                    .any(|name| is_santaro(name)),
            )
        })
        .unwrap_or(false)
}

pub fn json_with_server(existing: Option<&str>, entry: Value) -> Result<Option<String>> {
    let mut root: Value = match existing.map(str::trim).filter(|t| !t.is_empty()) {
        Some(text) => serde_json::from_str(text).context("config is not valid JSON")?,
        None => json!({}),
    };
    let object = root
        .as_object_mut()
        .context("config is not a JSON object")?;
    let servers = object
        .entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("`mcpServers` is not an object")?;
    if servers.keys().any(|name| is_santaro(name)) {
        return Ok(None);
    }
    servers.insert("santaro".into(), entry);
    Ok(Some(serde_json::to_string_pretty(&root)? + "\n"))
}

pub fn toml_with_server(existing: Option<&str>, exe: &Path) -> Result<Option<String>> {
    use toml_edit::{Array, DocumentMut, Item, Table, value};
    let mut doc: DocumentMut = existing
        .unwrap_or("")
        .parse()
        .context("config is not valid TOML")?;
    let servers = match doc.get_mut("mcp_servers") {
        Some(item) => item,
        None => {
            let mut table = Table::new();
            table.set_implicit(true);
            doc.insert("mcp_servers", Item::Table(table));
            &mut doc["mcp_servers"]
        }
    };
    let servers = servers
        .as_table_like_mut()
        .context("`mcp_servers` is not a table")?;
    if servers.iter().any(|(name, _)| is_santaro(name)) {
        return Ok(None);
    }
    let mut entry = Table::new();
    entry.insert("command", value(exe.to_string_lossy().into_owned()));
    entry.insert("args", value(Array::new()));
    servers.insert("santaro", Item::Table(entry));
    Ok(Some(doc.to_string()))
}

fn register_claude_code(env: &Env) -> Result<Change> {
    use std::process::{Command, Stdio};
    let path = env.home.join(".claude.json");
    let exe = env.exe.to_string_lossy().into_owned();
    let shown = if exe.contains(' ') {
        format!("\"{exe}\"")
    } else {
        exe.clone()
    };
    let manual = format!("claude mcp add --scope user santaro -- {shown}");
    let change = |status: String| Change {
        host: "Claude Code",
        path: path.clone(),
        status,
    };
    let Some(cli) = &env.claude else {
        return Ok(change(format!(
            "skipped: claude CLI not found; run `{manual}`"
        )));
    };
    let run = |args: &[&str]| {
        Command::new(cli)
            .args(args)
            .current_dir(&env.home)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("could not run `{}`", cli.display()))
    };
    if lists_santaro(&path) || run(&["mcp", "get", "santaro"])?.status.success() {
        return Ok(change("unchanged (MCP server)".into()));
    }
    if env.dry_run {
        return Ok(change(format!("would run `{manual}`")));
    }
    let added = run(&["mcp", "add", "--scope", "user", "santaro", "--", &exe])?;
    if !added.status.success() {
        bail!(
            "`claude mcp add` failed ({}); run `{manual}`",
            String::from_utf8_lossy(&added.stderr).trim()
        );
    }
    Ok(change("added via claude CLI (MCP server)".into()))
}

fn register_json(env: &Env, host: &'static str, path: PathBuf) -> Result<Change> {
    let existing = fs::read_to_string(&path).ok();
    let status = match json_with_server(existing.as_deref(), entry(env))? {
        None => "unchanged",
        Some(next) => {
            if !env.dry_run {
                backup(&path)?;
                write_atomic(&path, &next)?;
            }
            if existing.is_some() {
                "updated"
            } else {
                "created"
            }
        }
    };
    Ok(Change {
        host,
        path,
        status: format!("{status} (MCP server)"),
    })
}

fn guarded(host: &'static str, path: &Path, step: impl FnOnce() -> Result<Change>) -> Change {
    step().unwrap_or_else(|error| Change {
        host,
        path: path.to_path_buf(),
        status: format!("skipped: {error:#}"),
    })
}

pub fn install_hosts(env: &Env) -> Vec<Change> {
    let mut out = Vec::new();
    let home = &env.home;

    let claude_code = home.join(".claude").is_dir() || home.join(".claude.json").is_file();
    if claude_code {
        let skill = home.join(".claude/skills/build-with-baton/SKILL.md");
        out.push(guarded("Claude Code", &skill, || {
            put(env, "Claude Code", skill.clone(), &claude_skill())
        }));
        let config = home.join(".claude.json");
        out.push(guarded("Claude Code", &config, || {
            register_claude_code(env)
        }));
    } else {
        out.push(not_detected("Claude Code", home.join(".claude")));
    }

    for desktop in env.claude_desktop_configs() {
        if desktop.parent().is_some_and(Path::is_dir) {
            out.push(guarded("Claude Desktop", &desktop, || {
                register_json(env, "Claude Desktop", desktop.clone())
            }));
        } else {
            out.push(not_detected("Claude Desktop", desktop));
        }
    }

    if home.join(".codex").is_dir() {
        let skill = home.join(".codex/skills/build-with-baton/SKILL.md");
        out.push(guarded("Codex", &skill, || {
            put(env, "Codex", skill.clone(), &codex_skill())
        }));
        let agents = home.join(".codex/AGENTS.md");
        out.push(guarded("Codex", &agents, || {
            let current = fs::read_to_string(&agents).unwrap_or_default();
            put(
                env,
                "Codex",
                agents.clone(),
                &with_block(&current, &agents_block()),
            )
        }));
        let config = home.join(".codex/config.toml");
        out.push(guarded("Codex", &config, || {
            let existing = fs::read_to_string(&config).ok();
            let status = match toml_with_server(existing.as_deref(), &env.exe)? {
                None => "unchanged",
                Some(next) => {
                    if !env.dry_run {
                        backup(&config)?;
                        write_atomic(&config, &next)?;
                    }
                    if existing.is_some() {
                        "updated"
                    } else {
                        "created"
                    }
                }
            };
            Ok(Change {
                host: "Codex",
                path: config.clone(),
                status: format!("{status} (MCP server)"),
            })
        }));
    } else {
        out.push(not_detected("Codex", home.join(".codex")));
    }

    if home.join(".cursor").is_dir() {
        let rule = home.join(".cursor/rules/build-with-baton.mdc");
        out.push(guarded("Cursor", &rule, || {
            put(env, "Cursor", rule.clone(), &cursor_rule())
        }));
        let config = home.join(".cursor/mcp.json");
        out.push(guarded("Cursor", &config, || {
            register_json(env, "Cursor", config.clone())
        }));
    } else {
        out.push(not_detected("Cursor", home.join(".cursor")));
    }
    out
}

fn not_detected(host: &'static str, path: PathBuf) -> Change {
    Change {
        host,
        path,
        status: "skipped: not detected".into(),
    }
}
