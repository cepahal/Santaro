use std::{path::Path, process::Command};

#[derive(Clone, Copy)]
enum Language {
    Rust,
    Python,
    Toml,
    Yaml,
    Sql,
    Ignore,
}

fn language(path: &str) -> Option<Language> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if name == ".gitignore" {
        return Some(Language::Ignore);
    }
    match Path::new(name).extension().and_then(|ext| ext.to_str()) {
        Some("rs") => Some(Language::Rust),
        Some("py") => Some(Language::Python),
        Some("toml") => Some(Language::Toml),
        Some("yml" | "yaml") => Some(Language::Yaml),
        Some("sql") => Some(Language::Sql),
        Some("json" | "lock" | "md" | "txt") => None,
        _ => panic!("teach tests/no_comments.rs what a comment looks like in {path}"),
    }
}

fn starts_comment(text: &[u8], at: usize, language: Language) -> bool {
    let rest = &text[at..];
    let previous = at.checked_sub(1).map(|index| text[index]);
    let opens_word = previous.is_none_or(|byte| byte.is_ascii_whitespace());
    match language {
        Language::Rust => rest.starts_with(b"//") || rest.starts_with(b"/*"),
        Language::Sql => rest.starts_with(b"--") || rest.starts_with(b"/*"),
        Language::Yaml => rest[0] == b'#' && opens_word,
        Language::Python | Language::Toml => {
            rest[0] == b'#' && !(at == 0 && rest.starts_with(b"#!"))
        }
        Language::Ignore => {
            rest[0] == b'#'
                && text[..at]
                    .iter()
                    .rev()
                    .take_while(|byte| **byte != b'\n')
                    .all(u8::is_ascii_whitespace)
        }
    }
}

fn after(text: &[u8], from: usize, end: &[u8], escapes: bool) -> usize {
    let mut at = from;
    while at < text.len() && !text[at..].starts_with(end) {
        at += if escapes && text[at] == b'\\' { 2 } else { 1 };
    }
    (at + end.len()).min(text.len())
}

fn past_literal(text: &[u8], at: usize, language: Language) -> usize {
    let rest = &text[at..];
    match (language, rest[0]) {
        (Language::Ignore, _) => at + 1,
        (Language::Rust, b'r') => {
            let hashes = rest[1..].iter().take_while(|byte| **byte == b'#').count();
            if rest.get(hashes + 1) != Some(&b'"') {
                return at + 1;
            }
            let mut end = vec![b'"'];
            end.resize(hashes + 1, b'#');
            after(text, at + hashes + 2, &end, false)
        }
        (Language::Rust, b'\'') => {
            if rest.get(1) == Some(&b'\\') {
                return after(text, at + 3, b"'", false);
            }
            let width = match rest.get(1) {
                Some(0xf0..) => 4,
                Some(0xe0..) => 3,
                Some(0xc0..) => 2,
                _ => 1,
            };
            if rest.get(width + 1) == Some(&b'\'') {
                at + width + 2
            } else {
                at + 1
            }
        }
        (Language::Yaml, b'"' | b'\'') if at > 0 && text[at - 1].is_ascii_alphanumeric() => at + 1,
        (Language::Python | Language::Toml, quote @ (b'"' | b'\''))
            if rest.starts_with(&[quote; 3]) =>
        {
            after(text, at + 3, &[quote; 3], quote == b'"')
        }
        (_, quote @ (b'"' | b'\'')) => {
            let escapes = quote == b'"' || matches!(language, Language::Python);
            after(text, at + 1, &[quote], escapes)
        }
        _ => at + 1,
    }
}

fn comment_lines(source: &str, language: Language) -> Vec<usize> {
    let text = source.as_bytes();
    let mut lines = Vec::new();
    let mut at = 0;
    while at < text.len() {
        if starts_comment(text, at, language) {
            lines.push(1 + text[..at].iter().filter(|byte| **byte == b'\n').count());
            at = if text[at..].starts_with(b"/*") {
                after(text, at + 2, b"*/", false)
            } else {
                after(text, at, b"\n", false)
            };
        } else {
            at = past_literal(text, at, language);
        }
    }
    lines
}

#[test]
fn the_checker_tells_comments_from_text() {
    for (language, source, lines) in [
        (Language::Rust, "let a = 1; // one\n/* two */\n", vec![1, 2]),
        (
            Language::Rust,
            r##"let a = r#"// "kept" /*"#; 'x'; &'a str"##,
            vec![],
        ),
        (
            Language::Python,
            "#!/usr/bin/env python\na = '#'  # one\n",
            vec![2],
        ),
        (
            Language::Toml,
            "a = \"\"\"\n# kept\n\"\"\"\n# one\n",
            vec![4],
        ),
        (Language::Yaml, "a: it's b#c\nd: '#' # one\n", vec![2]),
        (Language::Sql, "SELECT '--'; -- one\n", vec![1]),
        (Language::Ignore, "a#b\n# one\n", vec![2]),
    ] {
        assert_eq!(comment_lines(source, language), lines, "{source}");
    }
}

#[test]
fn the_repository_has_no_comments() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let listed = Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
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
        if path.is_empty() || !root.join(path).exists() {
            continue;
        }
        let Some(language) = language(path) else {
            continue;
        };
        let source = std::fs::read_to_string(root.join(path))
            .unwrap_or_else(|error| panic!("could not read {path}: {error}"));
        for line in comment_lines(&source, language) {
            found.push(format!("{path}:{line}: comments are not allowed"));
        }
    }
    assert!(found.is_empty(), "\n{}", found.join("\n"));
}
