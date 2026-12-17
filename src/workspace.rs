//! Isolated git worktrees, so overlapping writers can run at the same time.
//!
//! A workspace starts from a snapshot of the shared directory as it is on disk
//! (tracked and untracked, ignored files excluded), not from HEAD, so the agent
//! sees the same files it would have seen in place. Every git call runs with
//! `core.autocrlf=false`: snapshot, checkout, diff and apply all see raw bytes,
//! so line-ending conversion can never make a clean patch look conflicting.

use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

pub struct Workspace {
    /// The shared repository's top level.
    pub root: PathBuf,
    /// The worktree's top level.
    pub tree: PathBuf,
    /// Where the agent runs: the worktree, at the same subdirectory as the shared working_dir.
    pub run_dir: PathBuf,
    /// The snapshot commit the worktree started from.
    pub base: String,
}

/// What an isolated run changed, relative to its snapshot.
pub struct Patch {
    pub bytes: Vec<u8>,
    /// Changed paths, relative to the repository root, with forward slashes.
    pub files: Vec<String>,
}

pub enum Integration {
    Applied,
    /// The patch no longer applies to the shared tree; git's explanation.
    Conflict(String),
}

fn git(dir: &Path, path: &OsStr) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-c")
        .arg("core.autocrlf=false")
        .arg("-c")
        .arg("core.safecrlf=false")
        .current_dir(dir)
        .env("PATH", path)
        .env("GIT_TERMINAL_PROMPT", "0");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

fn run(mut command: Command, what: &str) -> Result<Output> {
    let output = command
        .output()
        .with_context(|| format!("running git {what}"))?;
    ensure!(
        output.status.success(),
        "git {what} failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(output)
}

fn text(output: Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// The repository root containing `dir`, when it is inside a git work tree.
pub fn repo_root(dir: &Path, path: &OsStr) -> Option<PathBuf> {
    let mut command = git(dir, path);
    command.args(["rev-parse", "--show-toplevel"]);
    let root = text(run(command, "rev-parse").ok()?);
    (!root.is_empty()).then(|| PathBuf::from(root))
}

/// Snapshots `dir`'s repository as it is on disk and checks it out under `parent`.
pub fn create(dir: &Path, parent: &Path, task: &str, path: &OsStr) -> Result<Workspace> {
    let root = repo_root(dir, path).context("not a git repository")?;
    // canonicalize returns \\?\ verbatim paths on Windows; keep plain ones for git and claims.
    let plain = |path: PathBuf| {
        let text = path.to_string_lossy();
        match text.strip_prefix(r"\\?\") {
            Some(rest) if !rest.starts_with("UNC") => PathBuf::from(rest),
            _ => path,
        }
    };
    let root = plain(fs::canonicalize(&root).unwrap_or(root));
    let dir = plain(fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()));
    let relative = dir
        .strip_prefix(&root)
        .map(Path::to_path_buf)
        .or_else(|_| {
            // canonicalize can disagree with git about a drive's case or prefix on Windows.
            let lower = |p: &Path| p.to_string_lossy().replace('\\', "/").to_lowercase();
            let (d, r) = (lower(&dir), lower(&root));
            d.strip_prefix(&r)
                .map(|rest| PathBuf::from(rest.trim_start_matches('/')))
                .context("working_dir is outside its repository")
        })?;
    fs::create_dir_all(parent)?;
    let index = parent.join(format!("{task}.index"));
    let _ = fs::remove_file(&index);
    let with_index = |args: &[&str]| {
        let mut command = git(&root, path);
        command.env("GIT_INDEX_FILE", &index).args(args);
        command
    };
    let head = {
        let mut command = git(&root, path);
        command.args(["rev-parse", "--verify", "--quiet", "HEAD"]);
        run(command, "rev-parse HEAD").ok().map(text)
    };
    if head.is_some() {
        run(with_index(&["read-tree", "HEAD"]), "read-tree")?;
    }
    run(with_index(&["add", "-A", "--", "."]), "add")?;
    let tree = text(run(with_index(&["write-tree"]), "write-tree")?);
    let _ = fs::remove_file(&index);
    let mut commit = git(&root, path);
    commit.args([
        "commit-tree",
        &tree,
        "-m",
        &format!("santaro snapshot for {task}"),
    ]);
    if let Some(head) = &head {
        commit.args(["-p", head]);
    }
    commit
        .env("GIT_AUTHOR_NAME", "Santaro")
        .env("GIT_AUTHOR_EMAIL", "santaro@localhost")
        .env("GIT_COMMITTER_NAME", "Santaro")
        .env("GIT_COMMITTER_EMAIL", "santaro@localhost");
    let base = text(run(commit, "commit-tree")?);
    let tree_dir = parent.join(task);
    let mut add = git(&root, path);
    add.args(["worktree", "add", "--detach", "--force"])
        .arg(&tree_dir)
        .arg(&base);
    run(add, "worktree add")?;
    let run_dir = tree_dir.join(&relative);
    fs::create_dir_all(&run_dir)?;
    Ok(Workspace {
        root,
        tree: tree_dir,
        run_dir,
        base,
    })
}

impl Workspace {
    /// Everything the run changed, added or deleted since the snapshot.
    pub fn capture(&self, path: &OsStr) -> Result<Patch> {
        let mut add = git(&self.tree, path);
        add.args(["add", "-A", "--", "."]);
        run(add, "add in workspace")?;
        let mut diff = git(&self.tree, path);
        diff.args(["diff", "--cached", "--binary", "--no-renames", &self.base]);
        let bytes = run(diff, "diff")?.stdout;
        let mut names = git(&self.tree, path);
        names.args([
            "diff",
            "--cached",
            "--name-only",
            "--no-renames",
            &self.base,
        ]);
        let files = text(run(names, "diff --name-only")?)
            .lines()
            .map(str::to_string)
            .filter(|line| !line.is_empty())
            .collect();
        Ok(Patch { bytes, files })
    }

    /// Applies the patch to the shared tree if it still applies cleanly.
    pub fn integrate(&self, patch: &Patch, path: &OsStr) -> Result<Integration> {
        integrate(&self.root, &patch.bytes, false, path)
    }

    pub fn remove(&self, path: &OsStr) {
        let mut remove = git(&self.root, path);
        remove
            .args(["worktree", "remove", "--force"])
            .arg(&self.tree);
        if run(remove, "worktree remove").is_err() {
            let _ = fs::remove_dir_all(&self.tree);
            let mut prune = git(&self.root, path);
            prune.args(["worktree", "prune"]);
            let _ = run(prune, "worktree prune");
        }
    }
}

/// Applies a saved patch to `root`. With `three_way`, overlapping hunks are merged
/// against the snapshot and left as conflict markers for a person or agent to resolve.
pub fn integrate(root: &Path, patch: &[u8], three_way: bool, path: &OsStr) -> Result<Integration> {
    if patch.is_empty() {
        return Ok(Integration::Applied);
    }
    let file = std::env::temp_dir().join(format!("santaro-{}.patch", uuid::Uuid::new_v4()));
    fs::write(&file, patch)?;
    let attempt = |extra: &[&str]| -> Result<Output> {
        let mut command = git(root, path);
        command.arg("apply").args(extra).arg(&file);
        command.output().context("running git apply")
    };
    let result = (|| {
        if three_way {
            let output = attempt(&["--3way", "--binary"])?;
            return Ok(if output.status.success() {
                Integration::Applied
            } else {
                Integration::Conflict(String::from_utf8_lossy(&output.stderr).trim().to_string())
            });
        }
        let check = attempt(&["--check", "--binary"])?;
        if !check.status.success() {
            return Ok(Integration::Conflict(
                String::from_utf8_lossy(&check.stderr).trim().to_string(),
            ));
        }
        let output = attempt(&["--binary"])?;
        if !output.status.success() {
            bail!(
                "git apply failed after a clean check: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(Integration::Applied)
    })();
    let _ = fs::remove_file(&file);
    result
}

/// The files a kept worktree changed since its snapshot, relative to the repository root.
pub fn patch_files(tree: &Path, path: &OsStr) -> Result<Vec<String>> {
    let mut add = git(tree, path);
    add.args(["add", "-A", "--", "."]);
    run(add, "add in workspace")?;
    let mut names = git(tree, path);
    names.args(["diff", "--cached", "--name-only", "--no-renames", "HEAD"]);
    Ok(text(run(names, "diff --name-only")?)
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

/// Three-way merges each changed file of a kept worktree into the shared tree, byte for byte:
/// base is the worktree's snapshot, "ours" the shared file now, "theirs" the worktree's file.
/// Overlapping edits are written with conflict markers. Returns the files that have markers.
pub fn merge_files(
    root: &Path,
    tree: &Path,
    files: &[String],
    path: &OsStr,
) -> Result<Vec<String>> {
    let scratch = tempfile_dir()?;
    let mut conflicted = Vec::new();
    for file in files {
        let base = {
            let mut show = git(tree, path);
            show.args(["show", &format!("HEAD:{file}")]);
            let output = show.output().context("running git show")?;
            output.status.success().then_some(output.stdout)
        };
        let theirs = fs::read(tree.join(file)).ok();
        let shared = root.join(file);
        let ours = fs::read(&shared).ok();
        match (base, ours, theirs) {
            // Deleted in the worktree: delete only if the shared copy is unchanged.
            (Some(base), Some(ours), None) => {
                if ours == base {
                    fs::remove_file(&shared)?;
                } else {
                    conflicted.push(file.clone());
                }
            }
            (_, _, None) => {}
            // New in the worktree and absent from the shared tree: just copy it.
            (_, None, Some(theirs)) => {
                if let Some(parent) = shared.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&shared, theirs)?;
            }
            (base, Some(ours), Some(theirs)) => {
                let write = |name: &str, bytes: &[u8]| -> Result<PathBuf> {
                    let file = scratch.join(name);
                    fs::write(&file, bytes)?;
                    Ok(file)
                };
                let (o, b, t) = (
                    write("ours", &ours)?,
                    write("base", base.as_deref().unwrap_or_default())?,
                    write("theirs", &theirs)?,
                );
                let mut merge = git(root, path);
                merge
                    .args([
                        "merge-file",
                        "-p",
                        "-L",
                        "shared tree",
                        "-L",
                        "snapshot",
                        "-L",
                        "isolated run",
                    ])
                    .arg(&o)
                    .arg(&b)
                    .arg(&t);
                let output = merge.output().context("running git merge-file")?;
                // Exit code: 0 clean, n > 0 conflicts, negative (or > 127) on error.
                match output.status.code() {
                    Some(0) => {}
                    Some(code) if (1..=127).contains(&code) => conflicted.push(file.clone()),
                    _ => bail!(
                        "git merge-file failed on {file}: {}",
                        String::from_utf8_lossy(&output.stderr).trim()
                    ),
                }
                fs::write(&shared, output.stdout)?;
            }
        }
    }
    let _ = fs::remove_dir_all(&scratch);
    Ok(conflicted)
}

fn tempfile_dir() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("santaro-merge-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path() -> std::ffi::OsString {
        std::env::var_os("PATH").unwrap_or_default()
    }

    fn sh(dir: &Path, args: &[&str]) {
        let mut command = git(dir, &path());
        command.args(args);
        run(command, args[0]).unwrap();
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        sh(dir.path(), &["init", "-q"]);
        fs::write(dir.path().join("a.txt"), "one\r\ntwo\r\nthree\r\n").unwrap();
        fs::write(dir.path().join("b.txt"), "b\n").unwrap();
        sh(dir.path(), &["add", "-A"]);
        sh(
            dir.path(),
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-qm",
                "init",
            ],
        );
        dir
    }

    #[test]
    fn two_writers_on_one_file_merge_back_when_their_edits_are_apart() {
        let repo = repo();
        // Uncommitted and untracked work is part of the snapshot.
        fs::write(repo.path().join("new.txt"), "untracked\n").unwrap();
        let workspaces = tempfile::tempdir().unwrap();
        let parent = workspaces.path().to_path_buf();
        let first = create(repo.path(), &parent, "first", &path()).unwrap();
        let second = create(repo.path(), &parent, "second", &path()).unwrap();
        assert!(first.run_dir.join("new.txt").is_file());
        // Claim paths compare as text: a \\?\ root would never match the shared tree's claims.
        assert!(!first.root.to_string_lossy().starts_with(r"\\?\"));
        fs::write(first.run_dir.join("a.txt"), "ONE\r\ntwo\r\nthree\r\n").unwrap();
        fs::write(second.run_dir.join("b.txt"), "B\n").unwrap();
        let p1 = first.capture(&path()).unwrap();
        let p2 = second.capture(&path()).unwrap();
        assert_eq!(p1.files, vec!["a.txt"]);
        assert!(matches!(
            first.integrate(&p1, &path()).unwrap(),
            Integration::Applied
        ));
        assert!(matches!(
            second.integrate(&p2, &path()).unwrap(),
            Integration::Applied
        ));
        // CRLF survives: the shared file is byte-for-byte what the agent wrote.
        assert_eq!(
            fs::read(repo.path().join("a.txt")).unwrap(),
            b"ONE\r\ntwo\r\nthree\r\n"
        );
        assert_eq!(fs::read(repo.path().join("b.txt")).unwrap(), b"B\n");
        first.remove(&path());
        second.remove(&path());
        assert!(!first.tree.exists());
    }

    #[test]
    fn overlapping_edits_report_a_conflict_and_leave_the_shared_tree_alone() {
        let repo = repo();
        let workspaces = tempfile::tempdir().unwrap();
        let parent = workspaces.path().to_path_buf();
        let first = create(repo.path(), &parent, "first", &path()).unwrap();
        let second = create(repo.path(), &parent, "second", &path()).unwrap();
        fs::write(first.run_dir.join("a.txt"), "uno\r\ntwo\r\nthree\r\n").unwrap();
        fs::write(second.run_dir.join("a.txt"), "eins\r\ntwo\r\nthree\r\n").unwrap();
        let p1 = first.capture(&path()).unwrap();
        let p2 = second.capture(&path()).unwrap();
        assert!(matches!(
            first.integrate(&p1, &path()).unwrap(),
            Integration::Applied
        ));
        assert!(matches!(
            second.integrate(&p2, &path()).unwrap(),
            Integration::Conflict(_)
        ));
        assert_eq!(
            fs::read(repo.path().join("a.txt")).unwrap(),
            b"uno\r\ntwo\r\nthree\r\n"
        );
        // Uncommitted shared changes are fine: a three-way merge keeps both sides.
        fs::write(second.run_dir.join("b.txt"), "B\n").unwrap();
        let files = vec!["a.txt".to_string(), "b.txt".to_string()];
        let conflicted = merge_files(&second.root, &second.tree, &files, &path()).unwrap();
        assert_eq!(conflicted, vec!["a.txt"]);
        let merged = String::from_utf8(fs::read(repo.path().join("a.txt")).unwrap()).unwrap();
        assert!(
            merged.contains("<<<<<<< shared tree")
                && merged.contains("uno")
                && merged.contains("eins")
        );
        assert_eq!(fs::read(repo.path().join("b.txt")).unwrap(), b"B\n");
    }
}
