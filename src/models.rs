//! Finding the local models this machine can run.
//!
//! Three sources, each reported, never skipped quietly:
//! - Ollama (`/api/tags` on the classifier's endpoint).
//! - OpenAI-compatible loopback servers: `[discovery].openai` entries, plus every provider in
//!   opencode's config whose `baseURL` is loopback (Magnitude registers itself there).
//! - Loose `.gguf` files under `[discovery].model_dirs` that no server offers yet.
//!
//! A source that cannot be read lands in `errors` with the reason, so a stopped server or a
//! typo'd URL shows up instead of looking like "no models".

use crate::{classifier::ollama_url, config::Config};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Model {
    /// The name to pass to the server that runs it (`run_local`'s `model` for Ollama).
    pub name: String,
    /// `ollama`, `openai:<base url>`, or `file`.
    pub source: String,
    /// Whether a running server offers it. A `file` model is found but not served.
    pub served: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Inventory {
    pub models: Vec<Model>,
    /// Sources that could not be read, with why.
    pub errors: Vec<String>,
}

impl Inventory {
    pub fn ollama_names(&self) -> Vec<&str> {
        self.models
            .iter()
            .filter(|model| model.source == "ollama")
            .map(|model| model.name.as_str())
            .collect()
    }
}

/// Ollama names compare loosely: `qwen3.5` means `qwen3.5:latest`.
pub fn same_ollama_model(a: &str, b: &str) -> bool {
    let full = |name: &str| {
        if name.contains(':') {
            name.to_ascii_lowercase()
        } else {
            format!("{}:latest", name.to_ascii_lowercase())
        }
    };
    full(a) == full(b)
}

/// Fails unless Ollama serves `model`, naming what it does serve.
pub fn require_ollama(inventory: &Inventory, model: &str, setting: &str) -> Result<()> {
    let names = inventory.ollama_names();
    if names.iter().any(|name| same_ollama_model(name, model)) {
        return Ok(());
    }
    let unreadable = inventory
        .errors
        .iter()
        .find(|error| error.starts_with("ollama"))
        .map(|error| format!(" ({error})"))
        .unwrap_or_default();
    anyhow::bail!(
        "Ollama does not have the model `{model}` that {setting} names{unreadable}. Installed: {}. Pull it with `ollama pull {model}` or change {setting}.",
        if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        }
    )
}

fn client(timeout: Duration) -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()?)
}

pub async fn discover(config: &Config) -> Inventory {
    let mut inventory = Inventory::default();
    let http = match client(Duration::from_secs(5)) {
        Ok(http) => http,
        Err(error) => {
            inventory.errors.push(format!("http client: {error:#}"));
            return inventory;
        }
    };

    let endpoint = config
        .local
        .endpoint
        .clone()
        .unwrap_or_else(|| config.classifier.endpoint.clone());
    match ollama(&http, &endpoint).await {
        Ok(models) => inventory.models.extend(models),
        Err(error) => inventory
            .errors
            .push(format!("ollama at {endpoint}: {error:#}")),
    }

    for server in openai_servers(config, &mut inventory.errors) {
        match openai(&http, &server).await {
            Ok(models) => inventory.models.extend(models),
            Err(error) => inventory
                .errors
                .push(format!("{} at {}: {error:#}", server.name, server.url)),
        }
    }

    for dir in model_dirs(config) {
        let depth = if Some(&dir) == home().as_ref() { 2 } else { 4 };
        gguf_files(&dir, depth, &mut inventory.models);
    }
    inventory
}

pub(crate) async fn ollama(http: &reqwest::Client, endpoint: &str) -> Result<Vec<Model>> {
    let tags: Value = http
        .get(ollama_url(endpoint, "api/tags")?)
        .send()
        .await
        .context("not reachable; is Ollama running?")?
        .error_for_status()?
        .json()
        .await?;
    let list = tags["models"]
        .as_array()
        .context("no models array in /api/tags")?;
    Ok(list
        .iter()
        .filter_map(|model| {
            Some(Model {
                name: model["name"].as_str()?.to_owned(),
                source: "ollama".into(),
                served: true,
                label: None,
                size_bytes: model["size"].as_u64(),
                path: None,
                hint: None,
            })
        })
        .collect())
}

#[derive(Clone, Debug, PartialEq)]
pub struct OpenAiServer {
    pub name: String,
    pub url: String,
    pub api_key: Option<String>,
    /// Display names by model id, from opencode's config.
    pub labels: Vec<(String, String)>,
}

fn openai_servers(config: &Config, errors: &mut Vec<String>) -> Vec<OpenAiServer> {
    let mut servers: Vec<OpenAiServer> = config
        .discovery
        .openai
        .iter()
        .map(|server| OpenAiServer {
            name: "openai".into(),
            url: server.url.clone(),
            api_key: server.api_key.clone(),
            labels: Vec::new(),
        })
        .collect();
    if config.discovery.opencode_providers
        && let Some(path) = home().map(|home| home.join(".config/opencode/opencode.json"))
        && path.is_file()
    {
        match fs::read_to_string(&path)
            .map_err(anyhow::Error::from)
            .and_then(|text| opencode_providers(&text))
        {
            Ok(found) => {
                for server in found {
                    if !servers.iter().any(|known| known.url == server.url) {
                        servers.push(server);
                    }
                }
            }
            Err(error) => errors.push(format!("opencode config {}: {error:#}", path.display())),
        }
    }
    servers
}

/// Loopback OpenAI-compatible providers in an opencode config.
pub fn opencode_providers(text: &str) -> Result<Vec<OpenAiServer>> {
    let config: Value = serde_json::from_str(text)?;
    let Some(providers) = config["provider"].as_object() else {
        return Ok(Vec::new());
    };
    Ok(providers
        .iter()
        .filter_map(|(name, provider)| {
            let url = provider["options"]["baseURL"]
                .as_str()?
                .trim_end_matches('/');
            ollama_url(url, "").ok()?;
            let labels = provider["models"]
                .as_object()
                .map(|models| {
                    models
                        .iter()
                        .filter_map(|(id, model)| {
                            Some((id.clone(), model["name"].as_str()?.to_owned()))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(OpenAiServer {
                name: format!("opencode provider {name}"),
                url: url.to_owned(),
                api_key: provider["options"]["apiKey"].as_str().map(str::to_owned),
                labels,
            })
        })
        .collect())
}

async fn openai(http: &reqwest::Client, server: &OpenAiServer) -> Result<Vec<Model>> {
    let url = reqwest::Url::parse(&format!("{}/models", server.url))?;
    ensure!(
        ollama_url(server.url.as_str(), "").is_ok(),
        "only loopback servers are queried"
    );
    let mut request = http.get(url);
    if let Some(key) = &server.api_key {
        request = request.bearer_auth(key);
    }
    let body: Value = request
        .send()
        .await
        .context("not reachable; is the server running?")?
        .error_for_status()?
        .json()
        .await
        .context("/models did not return JSON")?;
    let list = body["data"]
        .as_array()
        .context("no data array in /models")?;
    Ok(list
        .iter()
        .filter_map(|model| {
            let id = model["id"].as_str()?.to_owned();
            let label = server
                .labels
                .iter()
                .find(|(known, _)| *known == id)
                .map(|(_, label)| label.clone());
            Some(Model {
                name: id,
                source: format!("openai:{}", server.url),
                served: true,
                label,
                size_bytes: None,
                path: None,
                hint: None,
            })
        })
        .collect())
}

fn home() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn model_dirs(config: &Config) -> Vec<PathBuf> {
    if !config.discovery.model_dirs.is_empty() {
        return config.discovery.model_dirs.clone();
    }
    let Some(home) = home() else {
        return Vec::new();
    };
    vec![
        home.clone(),
        home.join("models"),
        home.join(".lmstudio/models"),
        home.join(".cache/lm-studio/models"),
    ]
}

/// Folders a model never lives in, skipped so scanning a home directory stays fast.
const SKIP: &[&str] = &[
    "appdata",
    "node_modules",
    ".git",
    ".cargo",
    ".rustup",
    ".ollama",
    ".magnitude",
    ".cache",
    "library",
];

pub fn gguf_files(dir: &Path, depth: u32, found: &mut Vec<Model>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if kind.is_dir() {
            if depth > 1 && !SKIP.contains(&name.as_str()) {
                gguf_files(&path, depth - 1, found);
            }
        } else if kind.is_file()
            && name.ends_with(".gguf")
            // Split weights: list the first part only.
            && !(name.contains("-of-") && !name.contains("00001-of-"))
            && !found
                .iter()
                .any(|model| model.path.as_deref() == Some(&*path.to_string_lossy()))
        {
            let stem = path
                .file_stem()
                .map(|stem| stem.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let shown = path.display();
            found.push(Model {
                name: stem.clone(),
                source: "file".into(),
                served: false,
                label: None,
                size_bytes: entry.metadata().ok().map(|meta| meta.len()),
                path: Some(path.to_string_lossy().into_owned()),
                hint: Some(format!(
                    "No server offers this file. To use it with run_local, write a Modelfile containing `FROM {shown}` and run `ollama create {stem} -f Modelfile`."
                )),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ollama_names_default_to_latest() {
        assert!(same_ollama_model("qwen3.5", "qwen3.5:latest"));
        assert!(same_ollama_model("Qwen3.5:2b", "qwen3.5:2b"));
        assert!(!same_ollama_model("qwen3.5:2b", "qwen3.5:4b"));
    }

    #[test]
    fn a_missing_model_names_what_is_installed() {
        let inventory = Inventory {
            models: vec![Model {
                name: "qwen3.5:2b".into(),
                source: "ollama".into(),
                served: true,
                label: None,
                size_bytes: None,
                path: None,
                hint: None,
            }],
            errors: Vec::new(),
        };
        assert!(require_ollama(&inventory, "qwen3.5:2b", "[classifier].model").is_ok());
        let error = require_ollama(&inventory, "qwen2.5-coder:3b", "[classifier].model")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("qwen2.5-coder:3b") && error.contains("qwen3.5:2b"),
            "{error}"
        );
    }

    #[test]
    fn reads_loopback_opencode_providers_only() {
        let text = r#"{"provider":{
            "magnitude":{"options":{"baseURL":"http://127.0.0.1:10100/inference/v1","apiKey":"k"},
                "models":{"m1":{"name":"Model One"}}},
            "remote":{"options":{"baseURL":"https://api.example.com/v1"}}}}"#;
        let servers = opencode_providers(text).unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].url, "http://127.0.0.1:10100/inference/v1");
        assert_eq!(servers[0].api_key.as_deref(), Some("k"));
        assert_eq!(servers[0].labels, vec![("m1".into(), "Model One".into())]);
    }

    #[test]
    fn finds_loose_gguf_files_and_skips_split_parts() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("muse-glimmer");
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("Muse-Glimmer-30B-Q4_K.gguf"), b"x").unwrap();
        fs::write(nested.join("big-00002-of-00003.gguf"), b"x").unwrap();
        fs::write(nested.join("notes.txt"), b"x").unwrap();
        let mut found = Vec::new();
        gguf_files(dir.path(), 2, &mut found);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].name, "muse-glimmer-30b-q4_k");
        assert!(!found[0].served);
        assert!(found[0].hint.as_deref().unwrap().contains("ollama create"));
    }
}
