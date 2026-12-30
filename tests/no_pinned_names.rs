use regex::Regex;
use std::{path::Path, process::Command};

const MODEL_HOME: &str = "src/defaults.rs";
const MODEL: &str = r"(?i)\b(?:gpt|claude|opus|sonnet|haiku|fable|gemini|gemma|qwen|llama|mistral|deepseek|codestral|grok)(?:[- ][a-z]+)*[-: .]?v?\d[\w.:-]*";
const APP_PATH: &str = r"(?i)\b[a-z][\w.]*_\d+\.\d+\.\d+|\bapp-\d+\.\d+\.\d+|(?:Program Files|AppData|WindowsApps|Cellar|\.nvm)[^']*[\\/][^\\/']*\d+\.\d+\.\d+";

fn outside_tests(source: &str) -> Vec<(usize, &str)> {
    let mut kept = Vec::new();
    let mut lines = source.lines().enumerate().peekable();
    while let Some((index, line)) = lines.next() {
        let opens_tests = line == "#[cfg(test)]"
            && lines
                .peek()
                .is_some_and(|(_, next)| next.starts_with("mod ") && next.ends_with('{'));
        if opens_tests {
            for (_, inner) in lines.by_ref() {
                if inner == "}" {
                    break;
                }
            }
        } else {
            kept.push((index + 1, line));
        }
    }
    kept
}

fn pinned(path: &str, source: &str) -> Vec<String> {
    let model = Regex::new(MODEL).expect("the model pattern compiles");
    let app_path = Regex::new(APP_PATH).expect("the app path pattern compiles");
    let mut found = Vec::new();
    for (line, text) in outside_tests(source) {
        if path != MODEL_HOME {
            for hit in model.find_iter(text) {
                found.push(format!(
                    "{path}:{line}: hardcoded model name {:?}: read it from config or the model list, or name the default in {MODEL_HOME}",
                    hit.as_str()
                ));
            }
        }
        for hit in app_path.find_iter(text) {
            found.push(format!(
                "{path}:{line}: hardcoded versioned app path {:?}: find the app at runtime",
                hit.as_str()
            ));
        }
    }
    found
}

#[test]
fn the_checker_finds_pinned_names() {
    for (source, hits) in [
        (r#"let a = "gpt-6.2-sol";"#, 1),
        (r#"let a = "ollama pull qwen3.5:4b";"#, 1),
        (
            r#"let a = "C:/Program Files/WindowsApps/OpenAI.Codex_26.1209.1.0_x64/codex.exe";"#,
            1,
        ),
        (r#"let a = ["claude", "opus"];"#, 0),
        (r#"let a = "http://127.0.0.1:11434";"#, 0),
        (
            "#[cfg(test)]\nmod tests {\n    \"gpt-6.2-sol\"\n}\nlet a = \"gpt-6.2-sol\";",
            1,
        ),
    ] {
        assert_eq!(pinned("src/a.rs", source).len(), hits, "{source}");
    }
    assert!(pinned(MODEL_HOME, r#""gpt-6.2-sol""#).is_empty());
}

#[test]
fn the_source_pins_no_models_or_app_versions() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let listed = Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            "src",
        ])
        .current_dir(root)
        .output()
        .expect("git lists the files to check");
    assert!(
        listed.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&listed.stderr)
    );
    let mut found = Vec::new();
    for path in String::from_utf8_lossy(&listed.stdout).split('\0') {
        if !path.ends_with(".rs") || !root.join(path).exists() {
            continue;
        }
        let source = std::fs::read_to_string(root.join(path))
            .unwrap_or_else(|error| panic!("could not read {path}: {error}"));
        found.extend(pinned(path, &source));
    }
    assert!(found.is_empty(), "\n{}", found.join("\n"));
}
