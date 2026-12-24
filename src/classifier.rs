use crate::config::ClassifierConfig;
use anyhow::{Context, Result, ensure};
use regex::RegexSet;
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{net::IpAddr, time::Duration};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    BoilerplateOrFeature,
    ResearchArchitectureOrReview,
    ComplexBugfixOrDebugging,
    General,
}

impl Category {
    pub fn name(self) -> &'static str {
        match self {
            Self::BoilerplateOrFeature => "boilerplate_or_feature",
            Self::ResearchArchitectureOrReview => "research_architecture_or_review",
            Self::ComplexBugfixOrDebugging => "complex_bugfix_or_debugging",
            Self::General => "general",
        }
    }
}

pub struct Classifier {
    ollama: Option<Ollama>,
    keywords: RegexSet,
}

struct Ollama {
    client: reqwest::Client,
    url: reqwest::Url,
    tags: reqwest::Url,
    model: String,
    timeout_ms: u64,
}

#[derive(Deserialize)]
struct OllamaTags {
    models: Vec<OllamaTag>,
}

#[derive(Deserialize)]
struct OllamaTag {
    name: String,
}

#[derive(Deserialize)]
struct OllamaResponse {
    response: String,
}

impl Classifier {
    pub fn new(config: &ClassifierConfig) -> Result<Self> {
        Ok(Self {
            ollama: config.enabled.then(|| Ollama::new(config)).transpose()?,
            keywords: RegexSet::new([
                r"(?i)\b(debug(ging)?|bug ?fix|root cause|stack trace|crash(es|ing)?|regression|race condition)\b",
                r"(?i)\b(research|architect(ure)?|review|compare|evaluate|investigate|design)\b",
                r"(?i)\b(implement|build|scaffold|boilerplate|feature|refactor|add)\b",
            ])?,
        })
    }

    pub async fn classify(&self, task: &str) -> Result<Category> {
        if let Some(ollama) = &self.ollama {
            return match ollama.classify(task).await {
                Ok(category) => Ok(category),
                Err(error) => Err(ollama
                    .explain(
                        error,
                        ", pass task_hint, or set [classifier].enabled = false to use keywords",
                    )
                    .await),
            };
        }
        Ok(match self.keywords.matches(task).iter().next() {
            Some(0) => Category::ComplexBugfixOrDebugging,
            Some(1) => Category::ResearchArchitectureOrReview,
            Some(2) => Category::BoilerplateOrFeature,
            _ => Category::General,
        })
    }

    pub async fn choose(
        &self,
        system: &str,
        prompt: &str,
        labels: &[&'static str],
    ) -> Result<&'static str> {
        let ollama = self.ollama.as_ref().context(
            "Automatic delegation needs the classifier model: set [classifier].enabled = true in the Santaro config, or define the flow in Baton's settings",
        )?;
        let reply = match ollama.generate(system, prompt, labels).await {
            Ok(reply) => reply,
            Err(error) => return Err(ollama.explain(error, "").await),
        };
        let chosen = reply.trim().trim_matches('"').trim_end_matches('.');
        labels
            .iter()
            .copied()
            .find(|label| label.eq_ignore_ascii_case(chosen))
            .with_context(|| {
                format!(
                    "The classifier model {} answered {:?} instead of one of {labels:?}",
                    ollama.model,
                    reply.chars().take(80).collect::<String>()
                )
            })
    }
}

pub fn ollama_url(endpoint: &str, path: &str) -> Result<reqwest::Url> {
    let base = reqwest::Url::parse(endpoint)?;
    let loopback = base.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    ensure!(
        matches!(base.scheme(), "http" | "https")
            && loopback
            && base.username().is_empty()
            && base.password().is_none()
            && base.query().is_none()
            && base.fragment().is_none(),
        "Ollama endpoint must be a loopback HTTP(S) URL"
    );
    Ok(reqwest::Url::parse(&format!(
        "{}/{path}",
        base.as_str().trim_end_matches('/')
    ))?)
}

impl Ollama {
    fn new(config: &ClassifierConfig) -> Result<Self> {
        let url = ollama_url(&config.endpoint, "api/generate")?;
        let tags = ollama_url(&config.endpoint, "api/tags")?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(config.timeout_ms))
            .build()?;
        Ok(Self {
            client,
            url,
            tags,
            model: config.model.clone(),
            timeout_ms: config.timeout_ms,
        })
    }

    async fn diagnose(&self, error: &anyhow::Error) -> String {
        let timed_out = error
            .chain()
            .filter_map(|cause| cause.downcast_ref::<reqwest::Error>())
            .any(reqwest::Error::is_timeout);
        let installed = async {
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(5))
                .build()?;
            let tags: OllamaTags = client
                .get(self.tags.clone())
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            anyhow::Ok(tags.models.iter().any(|tag| tag.name == self.model))
        }
        .await;
        match installed {
            Ok(false) => format!(
                "the model is NOT installed in Ollama. Run `ollama pull {}` or set [classifier].model to one `ollama list` shows.",
                self.model
            ),
            Err(_) => "Ollama is not answering at that endpoint. Start Ollama.".to_owned(),
            Ok(true) if timed_out => format!(
                "the model is installed, but the call timed out after [classifier].timeout_ms = {} ms. Loading a model into memory (a cold start, or after Ollama swapped in another model) can take 10+ seconds: raise timeout_ms to at least 20000.",
                self.timeout_ms
            ),
            Ok(true) => "the model is installed, but the call failed.".to_owned(),
        }
    }

    async fn explain(&self, error: anyhow::Error, otherwise: &str) -> anyhow::Error {
        let cause = self.diagnose(&error).await;
        error.context(format!(
            "The classifier model {} at {} failed: {cause} Fix [classifier] in the Santaro config ({}){otherwise}",
            self.model,
            self.url,
            crate::config::Config::path_hint(),
        ))
    }

    async fn generate(&self, system: &str, prompt: &str, labels: &[&str]) -> Result<String> {
        let shown = prompt.floor_char_boundary(8000.min(prompt.len()));
        let response: OllamaResponse = self
            .client
            .post(self.url.clone())
            .json(&json!({
                "model": self.model,
                "stream": false,
                "think": false,
                "keep_alive": "1m",
                "system": system,
                "prompt": &prompt[..shown],
                "format": { "type": "string", "enum": labels },
                "options": { "temperature": 0, "num_predict": 24, "num_ctx": 4096 }
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        Ok(response.response)
    }

    async fn classify(&self, task: &str) -> Result<Category> {
        let reply = self
            .generate(WORK, &work_question(task), &WORK_LABELS)
            .await?;
        parse_label(&reply).with_context(|| {
            format!(
                "Ollama returned an unknown kind of work: {:?}",
                reply.chars().take(80).collect::<String>()
            )
        })
    }
}

const WORK_CHARS: usize = 900;
const WORK_LABELS: [&str; 4] = ["build", "fix", "study", "other"];

pub const WORK: &str = "What kind of work is this task? Answer build, fix, study or other.
build: add, create, change, restyle, move, port or remove something. Most tasks are build.
fix: something behaves wrongly and must be repaired.
study: only read, check, compare, explain or design. No files are changed.
other: a trivial request that is not about a project.
Rules about tests, bug fixes or files not to touch do not decide the kind. Look at what must be done.
Examples:
Task: Read CLAUDE.md first, every bug fix needs a test. Add a settings tab next to Network. -> build
Task: The icon is blank. Make one from logo.png and use it in the build. -> build
Task: Create one HTML file that shows a clock. Do not touch other files. -> build
Task: Bug: the list stays empty after login. Find the cause and repair it. -> fix
Task: The count is wrong after a reload. -> fix
Task: Check that this service works. Do not edit files. Report what fails. -> study
Task: Explain how caching works here. -> study
Task: Return just the answer to 3+3. -> other";

pub fn work_question(task: &str) -> String {
    let start: String = task.chars().take(WORK_CHARS).collect();
    let words = start.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("Task: {words}\n\nWhat kind of work is it: build, fix, study or other? ->")
}

fn parse_label(reply: &str) -> Option<Category> {
    let label = reply
        .trim()
        .trim_matches('"')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    match label.as_str() {
        "build" => Some(Category::BoilerplateOrFeature),
        "fix" => Some(Category::ComplexBugfixOrDebugging),
        "study" => Some(Category::ResearchArchitectureOrReview),
        "other" => Some(Category::General),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quoted_and_cased_labels() {
        assert!(matches!(parse_label("\"other\""), Some(Category::General)));
        assert!(matches!(
            parse_label(" Build.\n"),
            Some(Category::BoilerplateOrFeature)
        ));
        assert!(parse_label("a feature, probably").is_none());
        assert!(WORK_LABELS.iter().all(|label| parse_label(label).is_some()));
    }

    #[test]
    fn a_long_task_is_cut_so_the_question_is_read_last() {
        let question = work_question(&"Añade una  pestaña\n".repeat(400));
        assert!(question.chars().count() < WORK_CHARS + 100);
        assert!(question.starts_with("Task: Añade una pestaña Añade"));
        assert!(question.ends_with("study or other? ->"));
    }

    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    async fn fake_ollama(installed: &'static str, delay: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buffer = vec![0; 16384];
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                    let (status, body) = if request.starts_with("GET /api/tags") {
                        (
                            "200 OK",
                            format!(r#"{{"models":[{{"name":"{installed}"}}]}}"#),
                        )
                    } else {
                        tokio::time::sleep(delay).await;
                        ("404 Not Found", r#"{"error":"model not found"}"#.to_owned())
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://{address}")
    }

    fn classifier(endpoint: String, timeout_ms: u64) -> Classifier {
        let config: ClassifierConfig = toml::from_str(&format!(
            "enabled = true\nendpoint = \"{endpoint}\"\nmodel = \"qwen3.5:0.8b\"\ntimeout_ms = {timeout_ms}\n"
        ))
        .unwrap();
        Classifier::new(&config).unwrap()
    }

    #[tokio::test]
    async fn a_missing_model_is_a_hard_stop_that_says_to_pull_it() {
        let endpoint = fake_ollama("qwen3.5:4b", Duration::ZERO).await;
        let error = classifier(endpoint, 5000)
            .classify("add a button")
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("NOT installed"), "{text}");
        assert!(text.contains("ollama pull qwen3.5:0.8b"), "{text}");
    }

    #[tokio::test]
    async fn a_slow_installed_model_says_it_timed_out_not_that_it_is_missing() {
        let endpoint = fake_ollama("qwen3.5:0.8b", Duration::from_secs(3)).await;
        let error = classifier(endpoint, 200)
            .classify("add a button")
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("installed, but the call timed out"), "{text}");
        assert!(!text.contains("NOT installed"), "{text}");
    }
}
