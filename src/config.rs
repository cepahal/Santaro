use anyhow::{Context, Result, ensure};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use std::{env, ffi::OsString, fs, path::PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Codex,
    Agy,
    Claude,
    /// opencode running a local model (e.g. qwen3.5:4b through Ollama).
    Opencode,
    /// Native file editing through the local Ollama HTTP API.
    Ollama,
}

impl Backend {
    pub const ALL: [Self; 5] = [
        Self::Codex,
        Self::Agy,
        Self::Claude,
        Self::Opencode,
        Self::Ollama,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Opencode => "opencode",
            Self::Ollama => "ollama",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|model| model.name() == name)
    }

    /// A local model: free to run, so never quota-gated or penalized.
    pub const fn is_local(self) -> bool {
        matches!(self, Self::Opencode | Self::Ollama)
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(skip)]
    pub source: String,
    pub state_dir: Option<PathBuf>,
    #[serde(default)]
    pub extra_path: Vec<PathBuf>,
    #[serde(default)]
    pub routing: Routing,
    #[serde(default)]
    pub classifier: ClassifierConfig,
    #[serde(default)]
    pub local: LocalConfig,
    #[serde(default)]
    pub discovery: DiscoveryConfig,
    pub backends: Backends,
}

/// Where `list_models` looks for local models besides Ollama.
#[derive(Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiscoveryConfig {
    /// Folders scanned for loose `.gguf` files. Empty means the home folder (two levels),
    /// `~/models`, and LM Studio's model folders.
    pub model_dirs: Vec<PathBuf>,
    /// Extra OpenAI-compatible loopback servers (`url` is the `/v1` base).
    pub openai: Vec<OpenAiServerConfig>,
    /// Also query every loopback provider in `~/.config/opencode/opencode.json`.
    pub opencode_providers: bool,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            model_dirs: Vec::new(),
            openai: Vec::new(),
            opencode_providers: true,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenAiServerConfig {
    pub url: String,
    pub api_key: Option<String>,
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
            max_steps: 14,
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
    /// Give delegated runs Santaro tools so they can hand subtasks to other backends.
    pub worker_delegation: bool,
    pub codex_relay: bool,
    /// Delegation layers below the orchestrator, 1 to 3. With 3, a layer-1 CLI can route to
    /// another CLI, which can route to the local model (opencode), which routes nowhere.
    pub max_depth: u8,
    /// Seconds a file claim lives without a heartbeat. A crashed run's claims expire after this.
    pub claim_lease_seconds: u64,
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
            codex_relay: true,
            max_depth: 3,
            claim_lease_seconds: 90,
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
            model: "qwen3.5:0.8b".into(),
            timeout_ms: 60000,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backends {
    pub codex: BackendConfig,
    pub agy: BackendConfig,
    pub claude: BackendConfig,
    /// Optional: opencode with a local model, e.g. qwen3.5:4b through Ollama.
    #[serde(default)]
    pub opencode: Option<BackendConfig>,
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

/// `SANTARO_CONFIG` always wins. The pre-rename settings (`LLM_ROUTER_CONFIG`, then
/// ~/.config/llm-router-mcp) apply only while no ~/.config/santaro config exists: a host
/// entry left over from the old name once kept a whole machine on a stale config.
fn choose_path(
    santaro_env: Option<PathBuf>,
    legacy_env: Option<PathBuf>,
    config: PathBuf,
    legacy: PathBuf,
) -> PathBuf {
    if let Some(path) = santaro_env {
        return path;
    }
    if config.exists() {
        return config;
    }
    match legacy_env {
        Some(path) => path,
        None if legacy.is_file() => legacy,
        None => config,
    }
}

pub fn custom_model(name: &str) -> bool {
    name.to_ascii_lowercase().contains("-santaro")
}

// The DB uses the same quota accounting interface for every backend. Native
// Ollama has no process, accounts, or billable usage.
static LOCAL_USAGE: std::sync::LazyLock<BackendConfig> =
    std::sync::LazyLock::new(|| BackendConfig {
        binary: PathBuf::new(),
        args: vec![],
        stdin_prompt: false,
        run_commands: false,
        five_hour_capacity: 1.0,
        weekly_capacity: 1.0,
        turn_weight: 0.0,
        byte_weight: 0.0,
        second_weight: 0.0,
        accounts: vec![],
    });

impl BackendConfig {
    pub fn estimate(&self, bytes: u64, seconds: f64) -> f64 {
        self.turn_weight + self.byte_weight * bytes as f64 + self.second_weight * seconds
    }
}

impl Config {
    /// The config file this process reads: `SANTARO_CONFIG`, else ~/.config/santaro.
    pub fn path() -> Result<PathBuf> {
        let home = home()?;
        Ok(choose_path(
            env::var_os("SANTARO_CONFIG").map(PathBuf::from),
            env::var_os("LLM_ROUTER_CONFIG").map(PathBuf::from),
            home.join(".config/santaro/config.toml"),
            home.join(".config/llm-router-mcp/config.toml"),
        ))
    }

    /// A legacy setting (`LLM_ROUTER_CONFIG`, ~/.config/llm-router-mcp) that `path` passed
    /// over because a Santaro config exists, so the log can name the file being ignored.
    pub fn ignored_legacy_path() -> Option<PathBuf> {
        let legacy = env::var_os("LLM_ROUTER_CONFIG").map(PathBuf::from)?;
        (env::var_os("SANTARO_CONFIG").is_none() && Self::path().ok()? != legacy).then_some(legacy)
    }

    /// The config path for an error message, naming SANTARO_CONFIG when that chose it.
    pub fn path_hint() -> String {
        let source = if env::var_os("SANTARO_CONFIG").is_some() {
            " (set by SANTARO_CONFIG)"
        } else {
            ""
        };
        match Self::path() {
            Ok(path)
                if !path.exists()
                    && source.is_empty()
                    && env::var_os("LLM_ROUTER_CONFIG").is_none() =>
            {
                format!("built-in defaults (no {})", path.display())
            }
            Ok(path) => format!("{}{source}", path.display()),
            Err(_) => "config path unknown".to_owned(),
        }
    }

    pub fn load() -> Result<Self> {
        let path = Self::path()?;
        if let Some(legacy) = Self::ignored_legacy_path() {
            tracing::warn!(
                ignored = %legacy.display(),
                using = %path.display(),
                "LLM_ROUTER_CONFIG names a pre-Santaro config; using the Santaro config instead. Remove LLM_ROUTER_CONFIG from the MCP host's server entry."
            );
        }
        let content = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    && env::var_os("SANTARO_CONFIG").is_none()
                    && env::var_os("LLM_ROUTER_CONFIG").is_none() =>
            {
                tracing::info!("Using built-in Santaro defaults");
                include_str!("../config.example.toml").to_string()
            }
            Err(err) => {
                return Err(err).with_context(|| format!("reading config {}", path.display()));
            }
        };
        let mut config: Self = toml::from_str(&content)
            .with_context(|| format!("parsing router config {}", path.display()))?;
        if env::var_os("SANTARO_CONFIG").is_none()
            && let Some(legacy) = Self::ignored_legacy_path()
            && legacy.is_file()
            && fs::canonicalize(&legacy)? != fs::canonicalize(&path)?
            && fs::read_to_string(&legacy)? != content
        {
            anyhow::bail!(
                "Conflicting configs {} and {}. Remove LLM_ROUTER_CONFIG or set SANTARO_CONFIG explicitly.",
                path.display(),
                legacy.display()
            );
        }
        if config
            .backends
            .opencode
            .as_ref()
            .is_some_and(|b| b.args.iter().any(|a| custom_model(a)))
        {
            tracing::warn!(
                "Ignoring custom Santaro model in [backends.opencode]. Using native Ollama."
            );
            config.backends.opencode = None;
        }
        ensure!(
            !custom_model(&config.classifier.model) && !custom_model(&config.local.model),
            "Replace custom Santaro models with qwen3.5:0.8b and qwen3.5:4b in {}",
            path.display()
        );
        config.source = Self::path_hint();
        config.validate()?;
        Ok(config)
    }

    pub fn backend(&self, model: Backend) -> &BackendConfig {
        match model {
            Backend::Ollama => &LOCAL_USAGE,
            Backend::Codex => &self.backends.codex,
            Backend::Agy => &self.backends.agy,
            Backend::Claude => &self.backends.claude,
            Backend::Opencode => self.backends.opencode.as_ref().unwrap_or(&LOCAL_USAGE),
        }
    }

    /// The backends this config sets up. Routing only ever picks from these.
    pub fn models(&self) -> Vec<Backend> {
        Backend::ALL
            .into_iter()
            .filter(|model| match model {
                Backend::Opencode => self.backends.opencode.is_some(),
                Backend::Ollama => self.local.enabled,
                _ => true,
            })
            .collect()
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
        for backend in self.models().into_iter().map(|model| self.backend(model)) {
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
        ensure!(
            self.backends
                .opencode
                .as_ref()
                .is_none_or(|backend| backend.accounts.is_empty()),
            "opencode runs a local model and takes no accounts"
        );
        ensure!(
            (1..=3).contains(&self.routing.max_depth)
                && (15..=3600).contains(&self.routing.claim_lease_seconds),
            "max_depth must be 1 to 3 and claim_lease_seconds 15 to 3600"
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
        for model in self.models() {
            let backend = self.backend(model);
            if model == Backend::Ollama {
                continue;
            }
            let name = model.name();
            ensure!(
                backend.binary.is_absolute() || backend.binary == std::path::Path::new("auto"),
                "{name} binary path must be absolute or auto"
            );
            #[cfg(windows)]
            ensure!(
                backend.binary == std::path::Path::new("auto")
                    || backend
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

#[cfg(test)]
mod tests {
    use super::choose_path;
    use std::path::PathBuf;

    #[test]
    fn a_santaro_config_beats_the_pre_rename_settings() {
        // The bug: a host entry still setting LLM_ROUTER_CONFIG kept Santaro on an old
        // config that sent opencode to a 35B model, though ~/.config/santaro existed.
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("santaro.toml");
        let legacy = dir.path().join("legacy.toml");
        let legacy_env = Some(PathBuf::from("old/llm-router-mcp/config.toml"));
        let choose = |santaro: Option<&str>, legacy_env: Option<PathBuf>| {
            choose_path(
                santaro.map(PathBuf::from),
                legacy_env,
                config.clone(),
                legacy.clone(),
            )
        };
        // No Santaro config yet: the old settings still work.
        assert_eq!(
            choose(None, legacy_env.clone()),
            legacy_env.clone().unwrap()
        );
        std::fs::write(&legacy, "").unwrap();
        assert_eq!(choose(None, None), legacy);
        std::fs::write(&config, "").unwrap();
        assert_eq!(choose(None, legacy_env.clone()), config);
        assert_eq!(choose(None, None), config);
        assert_eq!(
            choose(Some("explicit.toml"), legacy_env),
            PathBuf::from("explicit.toml")
        );
    }
}
