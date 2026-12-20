//! Rebuilds a stale router when startup fails.
//!
//! A router built before a config format change exits on the first parse error, and the MCP client
//! only sees the connection close. When startup fails and this binary is older than the source tree
//! it was built from, the router rebuilds itself with cargo into the same target directory, then runs
//! the new build with the same arguments and stdio. `SANTARO_REBUILT` keeps that from looping.

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::SystemTime,
};

const GUARD: &str = "SANTARO_REBUILT";

/// Tries to recover from a startup error. Returns only when no rebuild happened; otherwise the
/// process exits with the rebuilt router's status.
pub fn recover(error: &anyhow::Error) {
    if env::var_os(GUARD).is_some() || env::var_os("SANTARO_NO_REBUILD").is_some() {
        return;
    }
    match try_recover(error) {
        Ok(Some(code)) => std::process::exit(code),
        Ok(None) => {}
        Err(rebuild) => tracing::warn!(%rebuild, "Santaro could not rebuild itself"),
    }
}

fn try_recover(error: &anyhow::Error) -> anyhow::Result<Option<i32>> {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let manifest = source.join("Cargo.toml");
    if !manifest.is_file() {
        return Ok(None);
    }
    let exe = env::current_exe()?;
    // Only rebuild a binary that lives in a cargo profile directory: <target>/<release|debug>/exe.
    let Some(profile_dir) = exe.parent() else {
        return Ok(None);
    };
    let profile = profile_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if profile != "release" && profile != "debug" {
        return Ok(None);
    }
    let Some(target_dir) = profile_dir.parent() else {
        return Ok(None);
    };
    let built = fs::metadata(&exe)?.modified()?;
    if newest(&source)? <= built {
        return Ok(None);
    }

    tracing::warn!(%error, "Startup failed and the source is newer than this build; rebuilding");
    // Windows can't overwrite a running exe but can rename it.
    let aside = exe.with_extension(format!("old-{}.exe", std::process::id()));
    fs::rename(&exe, &aside)?;
    let mut build = Command::new(cargo());
    build
        .arg("build")
        .arg("--manifest-path")
        .arg(&manifest)
        .arg("--target-dir")
        .arg(target_dir)
        .arg("--bin")
        .arg(
            exe.file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("santaro-router"),
        );
    if profile == "release" {
        build.arg("--release");
    }
    // stdout is the MCP channel: keep cargo's output off it.
    let status = build
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .status();
    if !matches!(status, Ok(s) if s.success()) || !exe.is_file() {
        let _ = fs::rename(&aside, &exe);
        anyhow::bail!("cargo build failed: {status:?}");
    }
    // Windows keeps the running exe locked, so this usually waits for `sweep` on a later start.
    let _ = fs::remove_file(&aside);

    tracing::info!(path = %exe.display(), "Rebuilt; restarting");
    let status = Command::new(&exe)
        .args(env::args_os().skip(1))
        .env(GUARD, "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()?;
    Ok(Some(status.code().unwrap_or(1)))
}

/// Deletes builds set aside by earlier rebuilds once their processes have exited.
pub fn sweep() {
    let Ok(exe) = env::current_exe() else { return };
    let (Some(dir), Some(stem)) = (exe.parent(), exe.file_stem().and_then(|s| s.to_str())) else {
        return;
    };
    let prefix = format!("{stem}.old-");
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn cargo() -> PathBuf {
    env::var_os("CARGO")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("cargo"))
}

/// The latest modification time among the files that change what gets built.
fn newest(source: &Path) -> anyhow::Result<SystemTime> {
    let mut latest = SystemTime::UNIX_EPOCH;
    for file in ["Cargo.toml", "Cargo.lock", "build.rs"] {
        if let Ok(meta) = fs::metadata(source.join(file)) {
            latest = latest.max(meta.modified()?);
        }
    }
    let mut stack = vec![source.join("src")];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let meta = entry.metadata()?;
            if meta.is_dir() {
                stack.push(entry.path());
            } else {
                latest = latest.max(meta.modified()?);
            }
        }
    }
    Ok(latest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn newest_sees_nested_source_files() {
        let dir = std::env::temp_dir().join(format!("santaro-selfupdate-{}", std::process::id()));
        fs::create_dir_all(dir.join("src/inner")).unwrap();
        fs::write(dir.join("Cargo.toml"), "").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(dir.join("src/inner/a.rs"), "").unwrap();
        let file = fs::metadata(dir.join("src/inner/a.rs"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(newest(&dir).unwrap(), file);
        fs::remove_dir_all(dir).unwrap();
    }
}
