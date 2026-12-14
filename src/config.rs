use anyhow::{Context, Result, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use std::{env, ffi::OsString, fs, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Codex,
    Agy,
    Claude,
}

impl Backend {
    pub const ALL: [Self; 3] = [Self::Codex, Self::Agy, Self::Claude];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Claude => "claude",
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub state_dir: Option<PathBuf>,
    #[serde(default)]
    pub extra_path: Vec<PathBuf>,
    #[serde(default)]
    pub routing: Routing,
    #[serde(default)]
    pub classifier: ClassifierConfig,
    #[serde(default)]
    pub local: LocalConfig,
    pub backends: Backends,
}

/// The local model that runs shell commands for the orchestrator (`run_local`).
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalConfig {
    pub enabled: bool,
    /// Loopback Ollama URL. Defaults to the classifier's endpoint.
    pub endpoint: Option<String>,
    pub model: String,
    /// Deadline for one model reply.
    pub timeout_ms: u64,
    pub max_steps: u32,
    pub command_timeout_seconds: u64,
    pub output_bytes: usize,
}

impl Default for LocalConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            endpoint: None,
            model: "qwen3.5:4b".into(),
            timeout_ms: 120_000,
            max_steps: 8,
            command_timeout_seconds: 300,
            output_bytes: 65_536,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Routing {
    pub initially_enabled: bool,
    pub weekly_threshold_pct: f64,
    pub claude_penalty_pct: f64,
    pub timeout_seconds: u64,
    pub checkpoint_seconds: u64,
    pub failure_backoff_seconds: u64,
    pub quota_backoff_seconds: u64,
    pub output_bytes_per_stream: usize,
    /// Give delegated Codex and Claude runs Santaro tools so they can hand subtasks to agy or the local model.
    pub worker_delegation: bool,
}

impl Default for Routing {
    fn default() -> Self {
        Self {
            initially_enabled: true,
            weekly_threshold_pct: 75.0,
            claude_penalty_pct: 20.0,
            timeout_seconds: 900,
            checkpoint_seconds: 2,
            failure_backoff_seconds: 120,
            quota_backoff_seconds: 18_000,
            output_bytes_per_stream: 65_536,
            worker_delegation: true,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClassifierConfig {
    pub enabled: bool,
    pub endpoint: String,
    pub model: String,
    pub timeout_ms: u64,
}

impl Default for ClassifierConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            endpoint: "http://127.0.0.1:11434".into(),
            model: "qwen2.5-coder:3b".into(),
            timeout_ms: 1500,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backends {
    pub codex: BackendConfig,
    pub agy: BackendConfig,
    pub claude: BackendConfig,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendConfig {
    pub binary: PathBuf,
    pub args: Vec<String>,
    #[serde(default)]
    pub stdin_prompt: bool,
    /// Whether this CLI's permission mode lets it run shell commands unattended.
    /// When false, delegated prompts say so and ask for the commands to run instead.
    #[serde(default = "yes")]
    pub run_commands: bool,
    pub five_hour_capacity: f64,
    pub weekly_capacity: f64,
    #[serde(default = "one")]
    pub turn_weight: f64,
    #[serde(default = "byte_weight")]
    pub byte_weight: f64,
    #[serde(default = "second_weight")]
    pub second_weight: f64,
    /// Separate logins for this CLI (Codex: CODEX_HOME, Claude: CLAUDE_CONFIG_DIR). Santaro runs
    /// each task on the account with the most headroom and moves on when one hits its limit.
    #[serde(default)]
    pub accounts: Vec<Account>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Account {
    /// Short label, unique per backend.
    pub name: String,
    /// The folder this account's CLI keeps its login in.
    pub home: PathBuf,
}

fn yes() -> bool {
    true
}
fn one() -> f64 {
    1.0
}
fn byte_weight() -> f64 {
    0.00025
}
fn second_weight() -> f64 {
    0.01
}

impl BackendConfig {
    pub fn estimate(&self, bytes: u64, seconds: f64) -> f64 {
        self.turn_weight + self.byte_weight * bytes as f64 + self.second_weight * seconds
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = match env::var_os("SANTARO_CONFIG").or_else(|| env::var_os("LLM_ROUTER_CONFIG"))
        {
            Some(path) => PathBuf::from(path),
            None => {
                let home = home()?;
                let config = home.join(".config/santaro/config.toml");
                let legacy = home.join(".config/llm-router-mcp/config.toml");
                if !config.exists() && legacy.is_file() {
                    legacy
                } else {
                    config
                }
            }
        };
        let content = fs::read_to_string(&path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let config: Self = toml::from_str(&content).context("parsing router config")?;
        config.validate()?;
        Ok(config)
    }

    pub fn backend(&self, model: Backend) -> &BackendConfig {
        match model {
            Backend::Codex => &self.backends.codex,
            Backend::Agy => &self.backends.agy,
            Backend::Claude => &self.backends.claude,
        }
    }

    pub fn state_dir(&self) -> Result<PathBuf> {
        match &self.state_dir {
            Some(path) => Ok(path.clone()),
            None => Ok(home()?.join(".local/share/santaro")),
        }
    }

    pub fn legacy_state_dir(&self) -> Result<Option<PathBuf>> {
        if self.state_dir.is_some() {
            return Ok(None);
        }
        Ok(Some(home()?.join(".local/share/llm-router-mcp")))
    }

    pub fn child_path(&self) -> Result<OsString> {
        let parent = env::var_os("PATH").unwrap_or_default();
        let paths = self
            .extra_path
            .iter()
            .cloned()
            .chain(env::split_paths(&parent));
        env::join_paths(paths).context("building child PATH")
    }

    fn validate(&self) -> Result<()> {
        for backend in [
            &self.backends.codex,
            &self.backends.agy,
            &self.backends.claude,
        ] {
            let mut names = std::collections::HashSet::new();
            for account in &backend.accounts {
                ensure!(
                    !account.name.trim().is_empty() && names.insert(account.name.as_str()),
                    "account names must be nonempty and unique per backend"
                );
                ensure!(
                    account.home.is_absolute(),
                    "account home must be an absolute path"
                );
            }
        }
        ensure!(
            self.backends.agy.accounts.is_empty(),
            "agy has no per-account home folder; remove its accounts"
        );
        let routing = &self.routing;
        ensure!(
            routing.weekly_threshold_pct.is_finite()
                && routing.weekly_threshold_pct > 0.0
                && routing.weekly_threshold_pct <= 100.0,
            "weekly_threshold_pct must be in (0, 100]"
        );
        ensure!(
            routing.claude_penalty_pct.is_finite() && routing.claude_penalty_pct >= 0.0,
            "claude_penalty_pct must be finite and nonnegative"
        );
        ensure!(
            (1..=604_800).contains(&routing.timeout_seconds)
                && (1..=60).contains(&routing.checkpoint_seconds)
                && routing.failure_backoff_seconds <= 604_800
                && routing.quota_backoff_seconds <= 604_800
                && (1024..=1_048_576).contains(&routing.output_bytes_per_stream),
            "invalid runtime duration or output size"
        );
        ensure!(
            self.classifier.timeout_ms > 0,
            "classifier.timeout_ms must be positive"
        );
        ensure!(
            self.local.timeout_ms > 0
                && (1..=40).contains(&self.local.max_steps)
                && (1..=3600).contains(&self.local.command_timeout_seconds)
                && (1024..=1_048_576).contains(&self.local.output_bytes),
            "invalid [local] settings"
        );
        ensure!(
            self.state_dir
                .as_ref()
                .is_none_or(|path| path.is_absolute()),
            "state_dir must be absolute"
        );
        ensure!(
            self.extra_path.iter().all(|path| path.is_absolute()),
            "extra_path entries must be absolute"
        );
        self.child_path()?;
        for model in Backend::ALL {
            let backend = self.backend(model);
            let name = model.name();
            ensure!(
                backend.binary.is_absolute(),
                "{name} binary path must be absolute"
            );
            #[cfg(windows)]
            ensure!(
                backend
                    .binary
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("exe")),
                "{name} binary must be a native .exe on Windows"
            );
            ensure!(
                [backend.five_hour_capacity, backend.weekly_capacity]
                    .iter()
                    .all(|value| value.is_finite() && *value > 0.0)
                    && [
                        backend.turn_weight,
                        backend.byte_weight,
                        backend.second_weight
                    ]
                    .iter()
                    .all(|value| value.is_finite() && *value >= 0.0),
                "invalid capacity or weights for {name}"
            );
            let placeholders = backend
                .args
                .iter()
                .filter(|arg| prompt_prefix(arg).is_some())
                .count();
            ensure!(
                placeholders == usize::from(!backend.stdin_prompt)
                    && backend
                        .args
                        .iter()
                        .all(|arg| prompt_prefix(arg).is_some() || !arg.contains("{prompt}")),
                "{name} must use one standalone {{prompt}} or --flag={{prompt}} argument or stdin_prompt"
            );
        }
        Ok(())
    }
}

fn home() -> Result<PathBuf> {
    let path = if cfg!(windows) {
        env::var_os("USERPROFILE")
    } else {
        env::var_os("HOME")
    };
    path.map(PathBuf::from)
        .context("home directory unavailable")
}

pub fn prompt_prefix(arg: &str) -> Option<&str> {
    let prefix = arg.strip_suffix("{prompt}")?;
    (prefix.is_empty()
        || prefix
            .strip_prefix("--")
            .and_then(|flag| flag.strip_suffix('='))
            .is_some_and(|flag| {
                !flag.is_empty() && flag.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            }))
    .then_some(prefix)
}
