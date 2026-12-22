use crate::config::Backend;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

pub const CHAIN_VAR: &str = "SANTARO_CHAIN";
pub const RECEIPT_VAR: &str = "SANTARO_RECEIPT";
const MAX_LAYERS: usize = 8;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Layer {
    pub backend: Backend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl Layer {
    pub fn flags(&self) -> String {
        match &self.model {
            Some(model) => format!("--model {} --model-name {model}", self.backend.name()),
            None => format!("--model {}", self.backend.name()),
        }
    }

    pub fn describe(&self) -> String {
        match &self.model {
            Some(model) => format!(
                "preferred_model=\"{}\", model_name=\"{model}\"",
                self.backend.name()
            ),
            None => format!("preferred_model=\"{}\"", self.backend.name()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chain(Vec<Layer>);

impl Chain {
    pub fn parse(text: &str) -> Result<Self> {
        let layers: Vec<Layer> = serde_json::from_str(text)
            .with_context(|| format!("{CHAIN_VAR} is not a list of delegation layers"))?;
        ensure!(
            (1..=MAX_LAYERS).contains(&layers.len()),
            "{CHAIN_VAR} needs 1 to {MAX_LAYERS} layers"
        );
        for model in layers.iter().filter_map(|layer| layer.model.as_deref()) {
            crate::runner::validate_model_name(model).map_err(anyhow::Error::msg)?;
        }
        Ok(Self(layers))
    }

    pub fn from_env() -> Result<Option<Self>> {
        match std::env::var(CHAIN_VAR) {
            Ok(text) if !text.trim().is_empty() => Self::parse(&text).map(Some),
            _ => Ok(None),
        }
    }

    pub fn text(&self) -> String {
        serde_json::to_string(&self.0).unwrap_or_default()
    }

    pub fn layers(&self) -> usize {
        self.0.len()
    }

    pub fn open(&self, depth: u8) -> Vec<&Layer> {
        self.0
            .iter()
            .enumerate()
            .skip(usize::from(depth))
            .filter(|(at, layer)| *at == usize::from(depth) || layer.backend.is_local())
            .map(|(_, layer)| layer)
            .collect()
    }

    pub fn closed(&self, depth: u8) -> Vec<Backend> {
        let open = self.open(depth);
        Backend::ALL
            .into_iter()
            .filter(|backend| !open.iter().any(|layer| layer.backend == *backend))
            .collect()
    }

    pub fn target(&self, depth: u8, worker: Backend) -> Option<&Layer> {
        self.open(depth)
            .into_iter()
            .find(|layer| worker != Backend::Codex || layer.backend.is_local())
    }
}

pub fn open_record(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

pub fn record(path: &std::path::Path, task_id: &str, backend: Backend) -> std::io::Result<()> {
    use std::io::Write;
    writeln!(open_record(path)?, "{task_id} {}", backend.name())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chain() -> Chain {
        Chain::parse(
            r#"[{"backend":"claude","model":"sonnet"},{"backend":"agy"},{"backend":"ollama","model":"qwen3.5:4b"}]"#,
        )
        .unwrap()
    }

    #[test]
    fn each_layer_may_use_the_next_one_or_a_later_local_one() {
        let chain = chain();
        let names = |depth| {
            chain
                .open(depth)
                .iter()
                .map(|layer| layer.backend)
                .collect::<Vec<_>>()
        };
        assert_eq!(names(0), [Backend::Claude, Backend::Ollama]);
        assert_eq!(names(1), [Backend::Agy, Backend::Ollama]);
        assert_eq!(names(2), [Backend::Ollama]);
        assert!(names(3).is_empty());
        assert!(chain.closed(0).contains(&Backend::Codex));
        assert!(!chain.closed(0).contains(&Backend::Ollama));
    }

    #[test]
    fn a_codex_worker_delegates_only_to_a_local_layer() {
        let chain = chain();
        assert_eq!(
            chain.target(1, Backend::Claude).map(|l| l.backend),
            Some(Backend::Agy)
        );
        assert_eq!(
            chain.target(1, Backend::Codex).map(|l| l.backend),
            Some(Backend::Ollama)
        );
        assert!(chain.target(3, Backend::Claude).is_none());
    }

    #[test]
    fn rejects_empty_or_malformed_flows() {
        for text in [
            "[]",
            "{}",
            r#"[{"backend":"gpt"}]"#,
            r#"[{"backend":"codex","model":"a b"}]"#,
        ] {
            assert!(Chain::parse(text).is_err(), "{text}");
        }
    }
}
