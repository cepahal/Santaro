use crate::{config::Backend, flow::Layer, models, router::Router};
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::LazyLock, time::Duration};

const BROAD_CHARS: usize = 600;
const SEVERAL_STEPS: usize = 3;
const TASK_CHARS: usize = 6000;
const SMALLEST_WORKER_BYTES: u64 = 1_500_000_000;
const SMALL_TIERS: [&str; 7] = ["haiku", "luna", "mini", "nano", "lite", "spark", "tiny"];
const CAPABLE_LOCAL_BILLIONS: f32 = 14.0;

static SIZE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(\d+(?:\.\d+)?)b(?:$|[^a-z])").expect("valid model size regex"));

const ROUTE: &str = "You decide who does a coding task. Output exactly one word: local or team. local: one small edit in a single file. team: several files, the whole project, investigation, review, design, debugging, or many steps.
Examples:
Task: Fix a typo in one file. -> local
Task: Change one setting value in a config file. -> local
Task: Add one small function to a file. -> local
Task: Add a login system to the app. -> team
Task: Find and fix an intermittent crash. -> team
Task: Redesign how data is stored. -> team
Task: Change how every screen looks. -> team
Task: Check all the code for problems. -> team";

const KIND: &str = "What kind of work is this task? Output one word. build: write or change features. fix: something is broken, find why and repair it. study: only read, review, compare, explain or design.
Examples:
Task: Add a settings page. -> build
Task: The app crashes on start. -> fix
Task: Explain how caching works here. -> study";

static BROAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(whole|entire|every|everywhere|across|codebase|flaky|intermittent(ly)?|randomly|investigate|audit|architecture|migrat(e|ion)|refactor|redesign|bug|debug(ging)?|crash(es|ed|ing)?|broken|failing|regression|race condition|memory leak|not working|does nothing|find (out )?why)\b")
        .expect("valid breadth regex")
});

static MANY_PARTS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\b(port|convert|rewrite|rebuild|overhaul|translate|upgrade|integrate)\b|\b(all|both|each of) (the |of the |my )?(\d+|two|three|four|five|windows|screens|pages|files|modules)\b|\b(create|build|make|design|implement|add|write)\b[^.\n]{0,60}\b(app|application|dashboard|system|website|service|pipeline|executable|extension|engine)\b)")
        .expect("valid multi-part regex")
});

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub id: String,
    pub backend: Backend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub task: String,
    pub orchestrator: Agent,
    #[serde(default)]
    pub workers: Vec<Agent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Build,
    Fix,
    Study,
}

#[derive(Debug, Serialize)]
pub struct Plan {
    pub intermediate: Option<Agent>,
    pub local: Option<Agent>,
    pub kind: Option<Kind>,
    pub reason: String,
    pub chain: Vec<Layer>,
}

impl Plan {
    fn new(
        intermediate: Option<Agent>,
        local: Option<Agent>,
        kind: Option<Kind>,
        reason: String,
    ) -> Self {
        let chain = intermediate
            .iter()
            .chain(&local)
            .map(|agent| Layer {
                backend: agent.backend,
                model: agent.model.clone(),
            })
            .collect();
        Self {
            intermediate,
            local,
            kind,
            reason,
            chain,
        }
    }
}

fn small(agent: &Agent) -> bool {
    let name = agent
        .model
        .as_deref()
        .unwrap_or(&agent.id)
        .to_ascii_lowercase();
    if name
        .split(|letter: char| !letter.is_ascii_alphanumeric())
        .any(|word| SMALL_TIERS.contains(&word))
    {
        return true;
    }
    let billions = SIZE
        .captures_iter(&name)
        .last()
        .and_then(|found| found[1].parse::<f32>().ok());
    match billions {
        Some(billions) => billions < CAPABLE_LOCAL_BILLIONS,
        None => agent.backend == Backend::Ollama,
    }
}

fn configured_codex_model(home: Option<&Path>) -> Option<String> {
    let text = std::fs::read_to_string(home?.join("config.toml")).ok()?;
    let config: toml::Table = toml::from_str(&text).ok()?;
    config.get("model")?.as_str().map(str::to_owned)
}

fn resolved(agent: &Agent) -> Agent {
    let mut agent = agent.clone();
    if agent.backend == Backend::Codex && agent.model.is_none() {
        agent.model = configured_codex_model(crate::runner::codex_home().as_deref());
    }
    agent
}

fn broad(task: &str) -> bool {
    task.chars().count() > BROAD_CHARS
        || BROAD.is_match(task)
        || MANY_PARTS.is_match(task)
        || task
            .split(['.', ';', '\n'])
            .filter(|part| part.split_whitespace().count() > 2)
            .count()
            >= SEVERAL_STEPS
}

fn ranked<'a>(workers: &'a [Agent], orchestrator: &Agent, kind: Kind) -> Vec<&'a Agent> {
    let order = match kind {
        Kind::Build => [Backend::Codex, Backend::Claude, Backend::Agy],
        Kind::Fix => [Backend::Claude, Backend::Codex, Backend::Agy],
        Kind::Study => [Backend::Agy, Backend::Claude, Backend::Codex],
    };
    let mut found: Vec<&Agent> = workers
        .iter()
        .filter(|agent| order.contains(&agent.backend))
        .filter(|agent| agent.backend != orchestrator.backend || agent.model != orchestrator.model)
        .collect();
    found.sort_by_key(|agent| {
        let preferred = match agent.backend {
            Backend::Claude => agent.model.as_deref() == Some("sonnet"),
            Backend::Codex => agent.model.is_none(),
            _ => true,
        };
        (
            small(agent),
            agent.backend == orchestrator.backend,
            order.iter().position(|backend| *backend == agent.backend),
            !preferred,
        )
    });
    found
}

async fn local_agent(router: &Router, workers: &[Agent]) -> Result<Option<Agent>> {
    let config = router.config();
    if !config.local.enabled {
        return Ok(None);
    }
    let endpoint = config
        .local
        .endpoint
        .as_ref()
        .unwrap_or(&config.classifier.endpoint);
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()?;
    let installed = models::ollama(&http, endpoint)
        .await
        .with_context(|| format!("Ollama at {endpoint} is unavailable. Start Ollama"))?;
    let size = |name: &str| {
        installed
            .iter()
            .find(|model| models::same_ollama_model(&model.name, name))
            .map(|model| model.size_bytes.unwrap_or(0))
    };
    let chosen = if size(&config.local.model).is_some() {
        Some(config.local.model.clone())
    } else {
        workers
            .iter()
            .filter(|agent| agent.backend == Backend::Ollama)
            .filter_map(|agent| agent.model.as_deref())
            .filter_map(|name| Some((size(name)?, name)))
            .filter(|(bytes, name)| {
                *bytes >= SMALLEST_WORKER_BYTES && *name != config.classifier.model
            })
            .min()
            .map(|(_, name)| name.to_owned())
    };
    let Some(model) = chosen else {
        bail!(
            "No local model can take delegated work. Run `ollama pull {}` or set [local].model",
            config.local.model
        );
    };
    Ok(Some(Agent {
        id: format!("ollama:{model}"),
        backend: Backend::Ollama,
        model: Some(model),
    }))
}

pub async fn make(router: &Router, request: Request) -> Result<Plan> {
    let local = local_agent(router, &request.workers).await?;
    let task: String = request.task.chars().take(TASK_CHARS).collect();
    let question = format!("Task: {task} ->");
    if local.is_some() {
        let lead = resolved(&request.orchestrator);
        if small(&lead) && !broad(&request.task) {
            let name = lead.model.unwrap_or(lead.id);
            return Ok(Plan::new(
                None,
                local,
                None,
                format!("{name} is a small model, so only the local agent is added"),
            ));
        }
        let route = router
            .classifier()
            .choose(ROUTE, &question, &["local", "team"])
            .await?;
        if route == "local" && !broad(&request.task) {
            return Ok(Plan::new(
                None,
                local,
                None,
                "Qwen judged this a small single-file change".into(),
            ));
        }
    }
    let kind = match router
        .classifier()
        .choose(KIND, &question, &["build", "fix", "study"])
        .await?
    {
        "fix" => Kind::Fix,
        "study" => Kind::Study,
        _ => Kind::Build,
    };
    let label = match kind {
        Kind::Build => "building",
        Kind::Fix => "fixing",
        Kind::Study => "study",
    };
    let mut chosen = None;
    let mut blocked: Vec<String> = Vec::new();
    for agent in ranked(&request.workers, &request.orchestrator, kind) {
        if local.is_some() && small(&resolved(agent)) {
            continue;
        }
        let passes_on = local.is_none()
            || agent.backend == Backend::Claude
            || router.config().backend(agent.backend).run_commands;
        if !passes_on {
            continue;
        }
        if router.ready(agent.backend)? {
            chosen = Some(agent.clone());
            break;
        }
        let why = router.why_not_ready(agent.backend)?;
        if !blocked.contains(&why) {
            blocked.push(why);
        }
    }
    match (chosen, local) {
        (Some(agent), local) => Ok(Plan::new(
            Some(agent),
            local,
            Some(kind),
            format!("Qwen judged this {label} work that needs more than the local agent"),
        )),
        (None, Some(local)) => Ok(Plan::new(
            None,
            Some(local),
            Some(kind),
            if blocked.is_empty() {
                "No capable cloud agent is selected to sit in the middle, so only the local agent is added".into()
            } else {
                format!(
                    "No agent can sit in the middle ({}), so only the local agent is added",
                    blocked.join("; ")
                )
            },
        )),
        (None, None) => bail!(
            "Automatic delegation found no agent to delegate to: select another agent in Baton's settings or enable [local] in Santaro"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(backend: Backend, model: Option<&str>) -> Agent {
        Agent {
            id: format!("{}:{}", backend.name(), model.unwrap_or("default")),
            backend,
            model: model.map(str::to_owned),
        }
    }

    #[test]
    fn models_too_small_to_split_work_are_small() {
        for model in [
            "haiku",
            "claude-haiku-5-5",
            "gpt-6-luna",
            "gpt-5.1-codex-mini",
            "gpt-5-nano",
            "gemini-3.5-flash-lite",
            "gpt-5.3-codex-spark",
        ] {
            assert!(small(&agent(Backend::Codex, Some(model))), "{model}");
        }
        for model in [
            "qwen3.5:4b",
            "gemma3n:e4b",
            "llama3.2",
            "huihui_ai/qwen3.5-abliterated:4b",
        ] {
            assert!(small(&agent(Backend::Ollama, Some(model))), "{model}");
        }
        for model in [
            "sonnet",
            "opus",
            "gpt-6.1-sol",
            "gpt-6-astra",
            "gemini-3.1-pro",
        ] {
            assert!(!small(&agent(Backend::Agy, Some(model))), "{model}");
        }
        assert!(!small(&agent(Backend::Ollama, Some("qwen3.8:27b"))));
        assert!(!small(&agent(Backend::Codex, None)));
    }

    #[test]
    fn a_codex_agent_without_a_model_is_judged_by_the_codex_config() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(configured_codex_model(Some(home.path())), None);
        std::fs::write(home.path().join("config.toml"), "model = \"gpt-6-luna\"\n").unwrap();
        assert_eq!(
            configured_codex_model(Some(home.path())).as_deref(),
            Some("gpt-6-luna")
        );
    }

    #[test]
    fn broad_tasks_are_never_left_to_the_local_agent_alone() {
        for task in [
            "Add dark mode to the entire app.",
            "Translate the whole app into Spanish.",
            "The tests are flaky on Windows.",
            "The login button does nothing after the last release. Find the bug and fix it.",
        ] {
            assert!(broad(task), "{task}");
        }
        assert!(broad(&"word ".repeat(200)));
        for task in [
            "Port this app to typescript. All 3 windows need to keep working.",
            "Create a lightweight dashboard for me to add projects manually.",
            "Add a login system to the app.",
            "Rename the button. Then move it to the sidebar. Then update its tooltip text.",
        ] {
            assert!(broad(task), "{task}");
        }
        for task in [
            "Fix the typo in README.md.",
            "Change one setting value in a config file.",
            "Add one small function to a file.",
        ] {
            assert!(!broad(task), "{task}");
        }
    }

    #[test]
    fn the_middle_agent_fits_the_work_and_is_not_the_lead_or_a_small_one() {
        let workers = [
            agent(Backend::Claude, Some("haiku")),
            agent(Backend::Claude, Some("opus")),
            agent(Backend::Claude, Some("sonnet")),
            agent(Backend::Codex, Some("gpt-6.1-sol")),
            agent(Backend::Codex, None),
            agent(Backend::Ollama, Some("qwen3.5:4b")),
        ];
        let lead = agent(Backend::Codex, Some("gpt-6.1-sol"));
        let first = |kind| ranked(&workers, &lead, kind)[0].clone();
        assert_eq!(first(Kind::Fix), agent(Backend::Claude, Some("sonnet")));
        assert_eq!(first(Kind::Build), agent(Backend::Claude, Some("sonnet")));
        let lead = agent(Backend::Claude, Some("opus"));
        assert_eq!(
            ranked(&workers, &lead, Kind::Build)[0],
            &agent(Backend::Codex, None)
        );
        assert!(!ranked(&workers, &lead, Kind::Build).contains(&&lead));
        assert_eq!(
            ranked(&workers, &lead, Kind::Build).last(),
            Some(&&agent(Backend::Claude, Some("haiku")))
        );
    }
}
