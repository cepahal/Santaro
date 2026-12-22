use std::path::{Path, PathBuf};

pub const RUNNING: &str = env!("CARGO_PKG_VERSION");

fn checkout() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn parse(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| {
        let parts: Vec<&str> = line.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
    })
}

pub fn warning() -> Option<String> {
    check(&checkout(), RUNNING)
}

pub fn check(repo: &Path, running: &str) -> Option<String> {
    if !repo.join("Cargo.toml").is_file() {
        return None;
    }
    let file = repo.join("docs").join("version.md");
    let source = match std::fs::read_to_string(&file) {
        Ok(text) => match parse(&text) {
            Some(version) => version.to_owned(),
            None => {
                return Some(format!(
                    "SANTARO VERSION CHECK FAILED: {} has no x.y.z version line. Fix the file.",
                    file.display()
                ));
            }
        },
        Err(error) => {
            return Some(format!(
                "SANTARO VERSION CHECK FAILED: cannot read {}: {error}.",
                file.display()
            ));
        }
    };
    (source != running).then(|| {
        format!(
            "SANTARO VERSION MISMATCH: this Santaro is running version {running}, but the checkout at {} is version {source}. Results may come from outdated code. Tell the user, and rebuild with `cargo build --release` in that checkout (the santaro launcher swaps the new build in without a restart).",
            repo.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_md_matches_cargo_toml() {
        let text = std::fs::read_to_string(checkout().join("docs/version.md")).unwrap();
        assert_eq!(
            parse(&text),
            Some(RUNNING),
            "update docs/version.md with Cargo.toml"
        );
        assert_eq!(warning(), None);
    }

    #[test]
    fn a_different_checkout_version_warns() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        std::fs::create_dir(dir.path().join("docs")).unwrap();
        std::fs::write(dir.path().join("docs/version.md"), "# Santaro\n\n1.1.0\n").unwrap();
        let warning = check(dir.path(), "1.0.0").unwrap();
        assert!(
            warning.contains("running version 1.0.0") && warning.contains("1.1.0"),
            "{warning}"
        );
        assert_eq!(check(dir.path(), "1.1.0"), None);
    }

    #[test]
    fn an_unreadable_version_file_warns() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        assert!(
            check(dir.path(), "1.0.0")
                .unwrap()
                .contains("VERSION CHECK FAILED")
        );
    }
}
