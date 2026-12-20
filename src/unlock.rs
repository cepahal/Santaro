//! Frees a running exe's path for `cargo build`.
//!
//! Windows locks a running exe against overwrite but allows renaming it. A process that calls
//! [`unlock_self`] renames its image to `<name>.running-<pid>.exe` and puts a copy back at the
//! original path, so cargo can replace it and the next launch picks up the new build. Shared by
//! the `santaro` launcher and `santaro-router` (via `#[path]`).

use std::{env, fs, path::PathBuf};

/// Deletes leftovers from earlier runs. Files still in use are locked and stay.
fn sweep(dir: &std::path::Path, stem: &str) {
    let prefix = format!("{stem}.running-");
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

/// On Windows, moves this process's exe aside and restores a copy at its path. Returns the
/// original path. Failures are returned: the caller decides whether they matter.
pub fn unlock_self() -> std::io::Result<PathBuf> {
    let exe = env::current_exe()?;
    if !cfg!(windows) {
        // Unix lets cargo replace a running binary's directory entry already.
        return Ok(exe);
    }
    let (Some(dir), Some(stem)) = (exe.parent(), exe.file_stem()) else {
        return Ok(exe);
    };
    let stem = stem.to_string_lossy().into_owned();
    sweep(dir, &stem);
    let aside = dir.join(format!("{stem}.running-{}.exe", std::process::id()));
    fs::rename(&exe, &aside)?;
    if let Err(error) = fs::copy(&aside, &exe) {
        // Put it back rather than leave the path empty for the next host launch.
        let _ = fs::rename(&aside, &exe);
        return Err(error);
    }
    Ok(exe)
}
