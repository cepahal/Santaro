use crate::discovery::{self, Command};
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    time::Duration,
};

pub const SERVER: &str = "keegan";
const READ_TOOLS: [&str; 3] = ["search_project", "list_projects", "santaro_activity"];
const WRITE_TOOLS: [&str; 2] = ["rebuild_project", "new_note"];
const KNOWN_SERVERS: [&str; 2] = [SERVER, "keegan-graphify"];
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
const QUESTION_CHARS: usize = 300;
const ANSWER_CHARS: usize = 3000;
const READ_ONLY: &str = "Keegan is read-only for you: never rebuild it or add notes. The orchestrator updates it after reviewing your work.";

#[derive(Debug, Clone, Deserialize)]
struct Project {
    name: String,
    root: PathBuf,
}

pub enum Access {
    Tool,
    Shell,
    Answer(String),
}

#[derive(Debug, Clone)]
pub struct Keegan {
    mcp: Option<Command>,
    cli: Option<Command>,
    project: Option<String>,
}

impl Keegan {
    pub fn for_dir(dir: &Path) -> Option<Self> {
        Self::in_registry(&discovery::home()?, dir)
    }

    pub fn in_registry(registry: &Path, dir: &Path) -> Option<Self> {
        let service = discovery::read_in(registry, SERVER)?;
        let cli = service
            .info
            .get("cli")
            .and_then(|cli| serde_json::from_value(cli.clone()).ok());
        let projects: Vec<Project> = service
            .info
            .get("projects")
            .and_then(|projects| serde_json::from_value(projects.clone()).ok())
            .unwrap_or_default();
        let dir = normalize(dir);
        let project = projects
            .into_iter()
            .filter(|project| dir.starts_with(normalize(&project.root)))
            .max_by_key(|project| project.root.as_os_str().len())
            .map(|project| project.name);
        Some(Self {
            mcp: service.mcp,
            cli,
            project,
        })
    }

    pub fn project(&self) -> Option<&str> {
        self.project.as_deref()
    }

    pub fn hint(&self, access: &Access) -> String {
        let Some(project) = &self.project else {
            return format!("\n\n{READ_ONLY}");
        };
        let how = match access {
            Access::Tool => format!(
                "Before reading many files, call the keegan search_project tool with project \"{project}\" and a focused question."
            ),
            Access::Shell => {
                let Some(cli) = &self.cli else {
                    return format!("\n\n{READ_ONLY}");
                };
                let mut call = vec![quote(&cli.command)];
                call.extend(cli.args.iter().map(|arg| quote(arg)));
                format!(
                    "Before reading many files, ask its code graph where things live: `{} search {} \"<question>\"`.",
                    call.join(" "),
                    quote(project)
                )
            }
            Access::Answer(answer) => {
                format!("Its code graph says this about your task:\n{answer}")
            }
        };
        format!("\n\nKeegan indexes this checkout as project \"{project}\". {how}\n\n{READ_ONLY}")
    }

    pub async fn lookup(&self, question: &str) -> Result<String> {
        let project = self
            .project
            .as_deref()
            .context("Keegan does not index this folder")?;
        let cli = self.cli.as_ref().context("Keegan registered no CLI")?;
        let question: String = question.chars().take(QUESTION_CHARS).collect();
        let mut command = tokio::process::Command::new(&cli.command);
        command
            .args(&cli.args)
            .args(["search", project, &question])
            .envs(&cli.env)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000);
        let output = tokio::time::timeout(LOOKUP_TIMEOUT, command.output())
            .await
            .context("Keegan did not answer in time")?
            .context("starting Keegan")?;
        ensure!(
            output.status.success(),
            "Keegan search failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8_lossy(&output.stdout)
            .trim()
            .chars()
            .take(ANSWER_CHARS)
            .collect())
    }

    pub fn claude_server(&self) -> Option<serde_json::Value> {
        let mcp = self.mcp.as_ref()?;
        Some(serde_json::json!({ "command": mcp.command, "args": mcp.args, "env": mcp.env }))
    }

    pub fn codex_args(&self, codex_home: Option<&Path>) -> Vec<String> {
        let mut settings = Vec::new();
        let mut names: Vec<String> = codex_home.map(configured_in_codex).unwrap_or_default();
        if names.is_empty() {
            let Some(mcp) = &self.mcp else {
                return Vec::new();
            };
            let text = |value: &str| toml::Value::String(value.to_owned()).to_string();
            settings.push(format!(
                "mcp_servers.{SERVER}.command={}",
                text(&mcp.command)
            ));
            let args = mcp
                .args
                .iter()
                .map(|arg| toml::Value::String(arg.clone()))
                .collect();
            settings.push(format!(
                "mcp_servers.{SERVER}.args={}",
                toml::Value::Array(args)
            ));
            for (key, value) in &mcp.env {
                settings.push(format!("mcp_servers.{SERVER}.env.{key}={}", text(value)));
            }
            names.push(SERVER.to_owned());
        }
        let tools = READ_TOOLS.map(|tool| format!("\"{tool}\"")).join(",");
        for name in names {
            settings.push(format!("mcp_servers.{name}.enabled_tools=[{tools}]"));
            settings.push(format!(
                "mcp_servers.{name}.default_tools_approval_mode=\"approve\""
            ));
        }
        settings
            .into_iter()
            .flat_map(|setting| ["--config".to_owned(), setting])
            .collect()
    }
}

pub fn claude_read_tools() -> Vec<String> {
    READ_TOOLS
        .iter()
        .map(|tool| format!("mcp__{SERVER}__{tool}"))
        .collect()
}

pub fn claude_write_tools(user_config: Option<&Path>) -> Vec<String> {
    let mut names: BTreeSet<String> = KNOWN_SERVERS.map(str::to_owned).into();
    names.extend(user_config.map(configured_in_claude).unwrap_or_default());
    names
        .iter()
        .flat_map(|name| WRITE_TOOLS.map(|tool| format!("mcp__{name}__{tool}")))
        .collect()
}

fn keegan_named(name: &str) -> bool {
    name.to_ascii_lowercase().contains(SERVER)
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn configured_in_codex(codex_home: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(codex_home.join("config.toml")) else {
        return Vec::new();
    };
    let Ok(config) = text.parse::<toml::Table>() else {
        return Vec::new();
    };
    config
        .get("mcp_servers")
        .and_then(toml::Value::as_table)
        .map(|servers| {
            servers
                .keys()
                .filter(|name| keegan_named(name))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn configured_in_claude(user_config: &Path) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(user_config) else {
        return Vec::new();
    };
    let Ok(config) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    config["mcpServers"]
        .as_object()
        .map(|servers| {
            servers
                .keys()
                .filter(|name| keegan_named(name))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn normalize(path: &Path) -> PathBuf {
    let text = path.to_string_lossy().replace('\\', "/");
    let text = text.trim_end_matches('/');
    PathBuf::from(if crate::claims::DISK_IGNORES_CAPITALS {
        text.to_lowercase()
    } else {
        text.to_owned()
    })
}

fn quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:\\".contains(c))
    {
        arg.to_owned()
    } else {
        format!("\"{}\"", arg.replace('"', "\\\""))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{Service, VERSION, write_in};

    fn registry(root: &Path) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let service = Service {
            version: VERSION,
            name: SERVER.into(),
            pid: None,
            mcp: Some(
                serde_json::from_value(serde_json::json!({
                    "command": "C:\\py\\python.exe", "args": ["-m", "keegan", "serve"]
                }))
                .unwrap(),
            ),
            http: None,
            launch: None,
            desktop: None,
            info: serde_json::json!({
                "cli": { "command": "python", "args": ["/opt/keegan/keegan.py"] },
                "projects": [{ "name": "Demo App", "root": root }],
            }),
        };
        write_in(dir.path(), &service).unwrap();
        dir
    }

    #[test]
    fn a_hint_names_the_project_only_inside_it_and_never_asks_for_a_rebuild() {
        let root = tempfile::tempdir().unwrap();
        let dir = registry(root.path());
        let inside = Keegan::in_registry(dir.path(), &root.path().join("src")).unwrap();
        assert_eq!(inside.project(), Some("Demo App"));
        let shell = inside.hint(&Access::Shell);
        assert!(shell.contains("search \"Demo App\""), "{shell}");
        assert!(!shell.contains("rebuild {"), "{shell}");
        assert!(inside.hint(&Access::Tool).contains("search_project"));
        let outside = Keegan::in_registry(dir.path(), &dir.path().join("other")).unwrap();
        assert!(!outside.hint(&Access::Tool).contains("Demo App"));
    }

    #[test]
    fn codex_gets_read_tools_only_and_reuses_the_users_own_entry() {
        let root = tempfile::tempdir().unwrap();
        let dir = registry(root.path());
        let keegan = Keegan::in_registry(dir.path(), root.path()).unwrap();
        let fresh = keegan.codex_args(None).join(" ");
        assert!(fresh.contains("mcp_servers.keegan.command="), "{fresh}");
        assert!(fresh.contains("default_tools_approval_mode=\"approve\""));
        assert!(!fresh.contains("rebuild_project"));
        for setting in keegan.codex_args(None).iter().skip(1).step_by(2) {
            let (_, value) = setting.split_once('=').unwrap();
            format!("value = {value}").parse::<toml::Table>().unwrap();
        }
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("config.toml"),
            "[mcp_servers.keegan-graphify]\ncommand = \"x\"\n",
        )
        .unwrap();
        let own = keegan.codex_args(Some(home.path())).join(" ");
        assert!(
            own.contains("mcp_servers.keegan-graphify.enabled_tools="),
            "{own}"
        );
        assert!(!own.contains("command="), "{own}");
    }

    #[test]
    fn claude_workers_are_denied_every_keegan_write_tool() {
        let denied = claude_write_tools(None);
        for name in [
            "mcp__keegan__rebuild_project",
            "mcp__keegan__new_note",
            "mcp__keegan-graphify__rebuild_project",
        ] {
            assert!(denied.iter().any(|tool| tool == name), "{denied:?}");
        }
        assert!(
            claude_read_tools()
                .iter()
                .all(|tool| !denied.contains(tool))
        );
    }
}
