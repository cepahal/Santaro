use crate::{
    classifier::ollama_url,
    config::{Backend, ClassifierConfig, Config, custom_model},
    locate, models,
};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

#[derive(Debug, Serialize, PartialEq)]
pub struct Agent {
    pub backend: Backend,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub label: String,
    pub efforts: Vec<String>,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Problem {
    pub backend: Backend,
    pub error: String,
}

#[derive(Debug, Serialize)]
pub struct Listing {
    pub version: u8,
    pub agents: Vec<Agent>,
    pub problems: Vec<Problem>,
}

fn agent(backend: Backend, model: Option<&str>, label: String, efforts: &[&str]) -> Agent {
    Agent {
        backend,
        model: model.map(str::to_owned),
        label,
        efforts: efforts.iter().map(|effort| (*effort).to_owned()).collect(),
    }
}

fn claude(catalog: &str) -> Result<Vec<Agent>> {
    let catalog: Value = serde_json::from_str(catalog)?;
    let config = &catalog["catalog"]["config"];
    let models = config["models"].as_array().context("no models array")?;
    let aliases = config["provider_alias_targets"]
        .as_object()
        .context("no model aliases")?;
    let mut current = Vec::new();
    let mut pinned = Vec::new();
    for model in models {
        let Some(id) = model["id"].as_str() else {
            continue;
        };
        let alias = aliases
            .iter()
            .find(|(_, target)| target["default"].as_str() == Some(id))
            .map(|(alias, _)| alias.as_str());
        if model["disabled"] == true {
            continue;
        }
        let efforts: Vec<&str> = model["runtime"]["effort_levels"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let efforts = if efforts.is_empty() {
            vec!["default"]
        } else {
            efforts
        };
        let name = model["name"].as_str().unwrap_or(id);
        let label = format!("Claude Code \u{b7} {name}");
        let group = if alias.is_some() {
            &mut current
        } else {
            &mut pinned
        };
        group.push(agent(
            Backend::Claude,
            Some(alias.unwrap_or(id)),
            label,
            &efforts,
        ));
    }
    let agents: Vec<Agent> = current.into_iter().chain(pinned).collect();
    anyhow::ensure!(!agents.is_empty(), "it lists no usable model");
    Ok(agents)
}

fn newest_claude_catalog(directory: &Path) -> Result<String> {
    let mut newest: Option<(u64, String)> = None;
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        let name = path.file_name().and_then(|name| name.to_str());
        if !name.is_some_and(|name| name.ends_with("-cc.json")) {
            continue;
        }
        let text = std::fs::read_to_string(&path)?;
        let fetched = serde_json::from_str::<Value>(&text)?["fetchedAt"]
            .as_u64()
            .unwrap_or(0);
        if newest.as_ref().is_none_or(|(at, _)| fetched > *at) {
            newest = Some((fetched, text));
        }
    }
    newest
        .map(|(_, text)| text)
        .context("no model catalog file")
}

fn account_claude_models() -> Result<Vec<Agent>> {
    let directory = std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| models::home().map(|home| home.join(".claude")))
        .context("home directory unavailable")?
        .join("cache/model-catalog");
    newest_claude_catalog(&directory)
        .and_then(|catalog| claude(&catalog))
        .with_context(|| {
            format!(
                "reading the Claude Code model list in {}; run `claude` once while signed in",
                directory.display()
            )
        })
}

fn codex(cache: &str) -> Result<Vec<Agent>> {
    let cache: Value = serde_json::from_str(cache)?;
    let mut listed: Vec<&Value> = cache["models"]
        .as_array()
        .context("no models array")?
        .iter()
        .filter(|model| model["visibility"] == "list")
        .collect();
    listed.sort_by_key(|model| model["priority"].as_i64().unwrap_or(i64::MAX));
    let agents: Vec<Agent> = listed
        .into_iter()
        .filter_map(|model| {
            let slug = model["slug"].as_str()?;
            let efforts: Vec<&str> = model["supported_reasoning_levels"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|level| level["effort"].as_str())
                .collect();
            let efforts = if efforts.is_empty() {
                vec!["default"]
            } else {
                efforts
            };
            let label = format!("Codex \u{b7} {slug}");
            Some(agent(Backend::Codex, Some(slug), label, &efforts))
        })
        .collect();
    anyhow::ensure!(!agents.is_empty(), "it lists no usable model");
    Ok(agents)
}

fn account_codex_models(home: Option<&Path>) -> Result<Vec<Agent>> {
    let path = home
        .context("home directory unavailable")?
        .join("models_cache.json");
    std::fs::read_to_string(&path)
        .map_err(anyhow::Error::from)
        .and_then(|cache| codex(&cache))
        .with_context(|| {
            format!(
                "reading the Codex model list {}; run `codex` once while signed in",
                path.display()
            )
        })
}

fn agy(settings: Option<&str>) -> Agent {
    let configured = settings
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|settings| settings["model"].as_str().map(str::to_owned));
    let name = configured.as_deref().unwrap_or("default model");
    let label = format!("Antigravity \u{b7} {name}");
    agent(Backend::Agy, None, label, &["default"])
}

fn completes(show: &Value) -> bool {
    show["capabilities"]
        .as_array()
        .is_none_or(|list| list.iter().any(|item| item == "completion"))
}

fn only_classifies(classifier: &ClassifierConfig, worker: &str, name: &str) -> bool {
    classifier.enabled
        && models::same_ollama_model(name, &classifier.model)
        && !models::same_ollama_model(name, worker)
}

async fn ollama(config: &Config) -> Result<Vec<Agent>> {
    let endpoint = config
        .local
        .endpoint
        .clone()
        .unwrap_or_else(|| config.classifier.endpoint.clone());
    let http = models::client(Duration::from_secs(5))?;
    let installed = models::ollama(&http, &endpoint)
        .await
        .with_context(|| format!("Ollama at {endpoint}"))?;
    let mut agents = Vec::new();
    for model in installed {
        if custom_model(&model.name)
            || only_classifies(&config.classifier, &config.local.model, &model.name)
        {
            continue;
        }
        let show: Value = http
            .post(ollama_url(&endpoint, "api/show")?)
            .json(&json!({ "model": model.name }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if completes(&show) {
            let label = format!("Local \u{b7} {}", model.name);
            agents.push(agent(
                Backend::Ollama,
                Some(&model.name),
                label,
                &["default"],
            ));
        }
    }
    Ok(agents)
}

pub async fn list(config: &Config) -> Result<Listing> {
    let child_path = config.child_path()?;
    let mut agents = Vec::new();
    let mut problems = Vec::new();
    let mut add = |backend, found: Result<Vec<Agent>>| match found {
        Ok(found) => agents.extend(found),
        Err(error) => problems.push(Problem {
            backend,
            error: format!("{error:#}"),
        }),
    };
    for (backend, binary) in locate::resolve_all(config, &child_path) {
        if backend == Backend::Opencode {
            continue;
        }
        let found = binary
            .map_err(anyhow::Error::msg)
            .and_then(|_| match backend {
                Backend::Claude => account_claude_models(),
                Backend::Codex => account_codex_models(crate::runner::codex_home().as_deref()),
                Backend::Agy => {
                    let settings = models::home()
                        .map(|home| home.join(".gemini/antigravity-cli/settings.json"))
                        .and_then(|path| std::fs::read_to_string(path).ok());
                    Ok(vec![agy(settings.as_deref())])
                }
                Backend::Opencode | Backend::Ollama => Ok(Vec::new()),
            });
        add(backend, found);
    }
    if config.local.enabled {
        add(Backend::Ollama, ollama(config).await);
    }
    Ok(Listing {
        version: 1,
        agents,
        problems,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_enabled_claude_model_is_listed_with_the_aliased_ones_first() {
        let catalog = r#"{"catalog":{"config":{
            "models":[
                {"id":"claude-newer-8","name":"Newer 8","runtime":{"effort_levels":["low"]}},
                {"id":"claude-gone-1","name":"Gone 1","disabled":true},
                {"id":"claude-newer-9","name":"Newer 9","runtime":{"effort_levels":["low","max"]}},
                {"id":"claude-small-2","name":"Small 2"}
            ],
            "provider_alias_targets":{
                "newer":{"default":"claude-newer-9"},
                "small":{"default":"claude-small-2"}
            }}}}"#;
        assert_eq!(
            claude(catalog).unwrap(),
            [
                agent(
                    Backend::Claude,
                    Some("newer"),
                    "Claude Code \u{b7} Newer 9".into(),
                    &["low", "max"],
                ),
                agent(
                    Backend::Claude,
                    Some("small"),
                    "Claude Code \u{b7} Small 2".into(),
                    &["default"],
                ),
                agent(
                    Backend::Claude,
                    Some("claude-newer-8"),
                    "Claude Code \u{b7} Newer 8".into(),
                    &["low"],
                ),
            ]
        );
        assert!(claude("{}").is_err());
    }

    #[test]
    fn codex_lists_only_visible_models_in_account_order() {
        let cache = r#"{"models":[
            {"slug":"second","visibility":"list","priority":2,"supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]},
            {"slug":"hidden","visibility":"hide","priority":1},
            {"slug":"first","visibility":"list","priority":1}]}"#;
        let found = codex(cache).unwrap();
        let slugs: Vec<_> = found.iter().filter_map(|a| a.model.as_deref()).collect();
        assert_eq!(slugs, ["first", "second"]);
        assert_eq!(found[0].efforts, ["default"]);
        assert_eq!(found[1].efforts, ["low", "high"]);
        assert!(codex(r#"{"models":[]}"#).is_err());
    }

    #[test]
    fn a_missing_codex_model_list_is_reported() {
        let home = tempfile::tempdir().unwrap();
        let error = account_codex_models(Some(home.path())).unwrap_err();
        assert!(format!("{error:#}").contains("models_cache.json"));
    }

    #[test]
    fn antigravity_offers_only_its_configured_model_and_never_names_it_to_the_cli() {
        let found = agy(Some(r#"{"model":"Gemini 4 Hydrogen (Medium)"}"#));
        assert_eq!(found.label, "Antigravity \u{b7} Gemini 4 Hydrogen (Medium)");
        assert_eq!(found.model, None);
        assert_eq!(agy(None).label, "Antigravity \u{b7} default model");
    }

    #[test]
    fn embedding_models_are_not_offered_as_agents() {
        assert!(!completes(&json!({ "capabilities": ["embedding"] })));
        assert!(completes(
            &json!({ "capabilities": ["completion", "tools"] })
        ));
        assert!(completes(&json!({})));
    }

    #[test]
    fn the_classifier_model_is_not_offered_as_an_agent_unless_it_is_also_the_worker() {
        let mut classifier = ClassifierConfig {
            model: "qwen3.5-router:0.8b".into(),
            ..ClassifierConfig::default()
        };
        assert!(only_classifies(
            &classifier,
            "qwen3.5:4b",
            "qwen3.5-router:0.8b"
        ));
        assert!(!only_classifies(&classifier, "qwen3.5:4b", "qwen3.5:4b"));
        assert!(!only_classifies(
            &classifier,
            "qwen3.5-router:0.8b",
            "qwen3.5-router:0.8b"
        ));
        classifier.enabled = false;
        assert!(!only_classifies(
            &classifier,
            "qwen3.5:4b",
            "qwen3.5-router:0.8b"
        ));
    }
}
