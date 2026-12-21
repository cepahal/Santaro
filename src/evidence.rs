//! Check for a real content change, even outside a Git checkout or in a dirty tree.
use crate::{config::Config, router::RouteRequest};
use anyhow::{Context, Result, ensure};
use std::{
    collections::BTreeMap,
    fs,
    hash::{DefaultHasher, Hasher},
    io::Read,
    path::{Component, Path, PathBuf},
};

pub struct Snapshot(BTreeMap<PathBuf, u64>);

pub fn relative(name: &str) -> Result<PathBuf> {
    let path = Path::new(name);
    ensure!(
        !name.trim().is_empty()
            && !name.contains(':')
            && path.components().all(|c| match c {
                Component::Normal(s) =>
                    !s.eq_ignore_ascii_case(".git")
                        && (!cfg!(windows) || !s.to_string_lossy().ends_with([' ', '.'])),
                Component::CurDir => true,
                _ => false,
            }),
        "Expected a relative project path, got {name:?}"
    );
    Ok(path.to_owned())
}

pub fn ignored(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|s| s.to_str()),
        Some(
            ".git"
                | "node_modules"
                | "__pycache__"
                | ".venv"
                | "target"
                | ".pytest_cache"
                | ".next"
                | ".cache"
        )
    )
}

impl Snapshot {
    pub fn capture(request: &RouteRequest, root: &Path, config: &Config) -> Result<Self> {
        let mut snapshot = Self(BTreeMap::new());
        if request.read_only {
            return Ok(snapshot);
        }
        let state = config.state_dir()?;
        if request.files.is_empty() {
            snapshot.visit(root, &state)?;
        } else {
            for file in &request.files {
                let path = root.join(relative(file)?);
                if path.try_exists()? {
                    ensure!(
                        path.canonicalize()?.starts_with(root.canonicalize()?),
                        "Claim outside working directory"
                    );
                    snapshot.visit(&path, &state)?;
                }
            }
        }
        Ok(snapshot)
    }

    fn visit(&mut self, path: &Path, state: &Path) -> Result<()> {
        if path == state {
            return Ok(());
        }
        let meta = fs::symlink_metadata(path)?;
        if meta.is_dir() {
            for entry in fs::read_dir(path)? {
                let child = entry?.path();
                if !ignored(&child) {
                    self.visit(&child, state)?;
                }
            }
        } else if meta.is_file() {
            ensure!(
                self.0.len() < 50000,
                "Too many files to verify. Declare specific files."
            );
            let mut file =
                fs::File::open(path).with_context(|| format!("checking {}", path.display()))?;
            let mut hash = DefaultHasher::new();
            let mut buf = [0; 8192];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hash.write(&buf[..n]);
            }
            self.0.insert(path.to_path_buf(), hash.finish());
        }
        Ok(())
    }

    pub fn check(&self, request: &RouteRequest, root: &Path, config: &Config) -> Result<()> {
        ensure!(
            request.read_only || self.0 != Self::capture(request, root, config)?.0,
            "No content changed in the requested files. For a review or question use read_only=true."
        );
        Ok(())
    }
}
