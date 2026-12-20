//! Finding each backend's executable.
//!
//! A configured `binary` is an absolute path that was right the day it was written. Store
//! packages, npm globals and self-updating CLIs move on every update, so a stale path turns
//! every task on that backend into `The system cannot find the path specified. (os error 3)`.
//!
//! Santaro resolves each backend once per process: the configured path, then the child `PATH`
//! (with Windows' executable extensions), then the places each CLI is known to put itself. A
//! discovered binary is checked against the subcommand and flags the config asks for, so a
//! same-named stub or helper is rejected rather than launched. A backend that resolves to
//! nothing is unavailable, with the reason, instead of failing task after task.

use crate::config::{Backend, BackendConfig};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Command,
};

/// Everything resolution may look at, so tests supply their own filesystem and environment.
pub struct Probe<'a> {
    /// The `PATH` a backend is launched with.
    pub path: &'a OsStr,
    /// Reads an environment variable (`USERPROFILE`, `HOME`, `CODEX_HOME`, `npm_config_prefix`).
    pub var: &'a dyn Fn(&str) -> Option<OsString>,
    /// Whether this path is a file that can be launched.
    pub is_file: &'a dyn Fn(&Path) -> bool,
    /// Whether this executable accepts `args`: `Some(stderr)` names what it refused.
    pub rejects: &'a dyn Fn(&Path, &[String]) -> Option<String>,
}

impl Probe<'_> {
    fn home(&self) -> Option<PathBuf> {
        let key = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        (self.var)(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    }

    fn dir(&self, key: &str, fallback: &str) -> Option<PathBuf> {
        match (self.var)(key).filter(|value| !value.is_empty()) {
            Some(value) => Some(PathBuf::from(value)),
            None => Some(self.home()?.join(fallback)),
        }
    }
}

/// Windows resolves a bare command name through these; Unix launches the file as it is.
const EXTENSIONS: &[&str] = if cfg!(windows) {
    &["exe", "cmd", "bat", "com"]
} else {
    &[""]
};

fn named(dir: &Path, name: &str) -> Vec<PathBuf> {
    EXTENSIONS
        .iter()
        .map(|extension| {
            if extension.is_empty() {
                dir.join(name)
            } else {
                dir.join(format!("{name}.{extension}"))
            }
        })
        .collect()
}

/// Where a CLI installs itself when it is not on `PATH`.
fn known_homes(model: Backend, probe: &Probe) -> Vec<PathBuf> {
    let name = model.name();
    let mut dirs = Vec::new();
    if model == Backend::Codex {
        // The Codex desktop app ships a CLI inside its own home, outside PATH.
        if let Some(codex) = probe.dir("CODEX_HOME", ".codex") {
            dirs.push(codex.join(".sandbox-bin"));
            dirs.push(codex.join("plugins/.plugin-appserver"));
        }
    }
    if model == Backend::Agy && cfg!(windows) {
        // agy's installer puts itself in %LOCALAPPDATA%\agy\bin and may not add it to PATH.
        if let Some(local) = probe.dir("LOCALAPPDATA", "AppData/Local") {
            dirs.push(local.join("agy/bin"));
        }
    }
    if model == Backend::Claude
        && let Some(home) = probe.home()
    {
        // Claude Code's local (non-global) install.
        dirs.push(home.join(".claude/local"));
    }
    if let Some(home) = probe.home() {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join("bin"));
    }
    // npm -g, where every one of these CLIs also publishes.
    if let Some(prefix) = probe.dir(
        "npm_config_prefix",
        if cfg!(windows) {
            "AppData/Roaming/npm"
        } else {
            ".npm-global"
        },
    ) {
        dirs.push(prefix.clone());
        dirs.push(prefix.join("bin"));
        dirs.push(prefix.join(format!("node_modules/{name}/bin")));
        dirs.push(prefix.join(format!("node_modules/@openai/{name}/bin")));
    }
    dirs
}

/// The subcommand and long flags the config launches this backend with. A binary that does not
/// accept them is the wrong program, whatever its name is.
fn required_args(config: &BackendConfig) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(first) = config.args.first()
        && !first.starts_with('-')
        && crate::config::prompt_prefix(first).is_none()
    {
        args.push(first.clone());
    }
    args.push("--help".to_owned());
    args
}

/// Flags from `config.args` that a help text must mention for the binary to be the right one.
fn required_flags(config: &BackendConfig) -> Vec<String> {
    config
        .args
        .iter()
        .filter_map(|arg| arg.split('=').next())
        .filter(|flag| flag.starts_with("--") && flag.len() > 2)
        .map(str::to_owned)
        .collect()
}

/// The executable to launch `model` with, or why there is none.
pub fn locate(
    model: Backend,
    config: &BackendConfig,
    probe: &Probe,
) -> std::result::Result<PathBuf, String> {
    if (probe.is_file)(&config.binary) {
        return Ok(config.binary.clone());
    }
    let name = model.name();
    let searched: Vec<PathBuf> = std::env::split_paths(probe.path)
        .chain(known_homes(model, probe))
        .flat_map(|dir| named(&dir, name))
        .collect();
    let mut refused = Vec::new();
    for candidate in searched.iter().filter(|path| (probe.is_file)(path)) {
        match (probe.rejects)(candidate, &required_args(config)) {
            None => return Ok(candidate.clone()),
            Some(reason) => refused.push(format!("{} ({reason})", candidate.display())),
        }
    }
    Err(unavailable(model, config, &refused))
}

fn unavailable(model: Backend, config: &BackendConfig, refused: &[String]) -> String {
    let name = model.name();
    let configured = config.binary.display();
    if refused.is_empty() {
        return format!(
            "{name} is not installed where Santaro can find it: the configured binary {configured} does not exist, and no `{name}` executable is on the router's PATH or in this CLI's usual install directories. Set [backends.{name}].binary in the Santaro config to the real path."
        );
    }
    format!(
        "{name}'s configured binary {configured} does not exist, and the `{name}` executables Santaro found do not accept the arguments the config launches it with: {}. Set [backends.{name}].binary to a CLI build that does.",
        refused.join("; ")
    )
}

/// Runs `binary args` and reports what it refused. Used once per discovered binary.
pub fn probe_command(binary: &Path, args: &[String], flags: &[String]) -> Option<String> {
    let output = match Command::new(binary).args(args).output() {
        Ok(output) => output,
        Err(error) => return Some(format!("could not run it: {error}")),
    };
    let subcommand = args.first().filter(|arg| *arg != "--help");
    if !output.status.success() {
        return Some(match subcommand {
            Some(name) => format!("`{name} --help` exited {}", output.status),
            None => format!("`--help` exited {}", output.status),
        });
    }
    let help = String::from_utf8_lossy(&output.stdout);
    let missing: Vec<&str> = flags
        .iter()
        .map(String::as_str)
        .filter(|flag| !help.contains(*flag))
        .collect();
    if missing.is_empty() {
        return None;
    }
    Some(format!("no {} in its help", missing.join(", ")))
}

/// How every backend in this config is launched, resolved once.
pub fn resolve_all(
    config: &crate::config::Config,
    child_path: &OsStr,
) -> Vec<(Backend, std::result::Result<PathBuf, String>)> {
    let var = |key: &str| std::env::var_os(key);
    let is_file = |path: &Path| path.is_file();
    config
        .models()
        .into_iter()
        .map(|model| {
            let backend = config.backend(model);
            let flags = required_flags(backend);
            let rejects =
                |binary: &Path, args: &[String]| probe_command(binary, args, flags.as_slice());
            let probe = Probe {
                path: child_path,
                var: &var,
                is_file: &is_file,
                rejects: &rejects,
            };
            (model, locate(model, backend, &probe))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn backend(binary: &str, args: &[&str]) -> BackendConfig {
        let args = args
            .iter()
            .map(|arg| toml::Value::String((*arg).to_owned()))
            .collect();
        let text = format!(
            "binary = {}\nargs = {}\nstdin_prompt = true\nfive_hour_capacity = 100\nweekly_capacity = 500\n",
            toml::Value::String(binary.to_owned()),
            toml::Value::Array(args),
        );
        toml::from_str(&text).expect("valid backend config")
    }

    fn codex() -> BackendConfig {
        backend(
            "/gone/codex.exe",
            &["exec", "--sandbox", "workspace-write", "--json", "-"],
        )
    }

    struct World {
        files: HashSet<String>,
        vars: Vec<(String, String)>,
        /// Executables that accept everything. Any other found file is refused.
        working: HashSet<String>,
    }

    impl World {
        fn new(files: &[&str], working: &[&str], vars: &[(&str, &str)]) -> Self {
            Self {
                files: files.iter().map(|f| f.to_lowercase()).collect(),
                working: working.iter().map(|f| f.to_lowercase()).collect(),
                vars: vars
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                    .collect(),
            }
        }

        fn locate(&self, path: &str) -> std::result::Result<PathBuf, String> {
            let var = |key: &str| {
                self.vars
                    .iter()
                    .find(|(name, _)| name == key)
                    .map(|(_, value)| OsString::from(value))
            };
            let key = |path: &Path| path.to_string_lossy().replace('\\', "/").to_lowercase();
            let is_file = |p: &Path| self.files.contains(&key(p));
            let rejects = |p: &Path, _: &[String]| {
                (!self.working.contains(&key(p))).then(|| "no exec subcommand".to_owned())
            };
            let probe = Probe {
                path: OsStr::new(path),
                var: &var,
                is_file: &is_file,
                rejects: &rejects,
            };
            super::locate(Backend::Codex, &codex(), &probe)
        }

        fn locate_as(
            &self,
            model: Backend,
            config: &BackendConfig,
        ) -> std::result::Result<PathBuf, String> {
            let var = |key: &str| {
                self.vars
                    .iter()
                    .find(|(name, _)| name == key)
                    .map(|(_, value)| OsString::from(value))
            };
            let key = |path: &Path| path.to_string_lossy().replace('\\', "/").to_lowercase();
            let is_file = |p: &Path| self.files.contains(&key(p));
            let rejects = |p: &Path, _: &[String]| {
                (!self.working.contains(&key(p))).then(|| "refused".to_owned())
            };
            let probe = Probe {
                path: OsStr::new(""),
                var: &var,
                is_file: &is_file,
                rejects: &rejects,
            };
            super::locate(model, config, &probe)
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_stale_agy_path_falls_back_to_its_localappdata_install() {
        let cli = "C:/u/grant/AppData/Local/agy/bin/agy.exe";
        let world = World::new(&[cli], &[cli], &[("USERPROFILE", "C:/u/grant")]);
        let config = backend("/gone/agy.exe", &["--print={prompt}"]);
        assert_eq!(
            world.locate_as(Backend::Agy, &config).unwrap(),
            PathBuf::from(cli)
        );
    }

    #[test]
    fn a_stale_claude_path_falls_back_to_its_local_install() {
        let cli = if cfg!(windows) {
            "C:/u/grant/.claude/local/claude.exe"
        } else {
            "C:/u/grant/.claude/local/claude"
        };
        let world = World::new(
            &[cli],
            &[cli],
            &[("USERPROFILE", "C:/u/grant"), ("HOME", "C:/u/grant")],
        );
        let config = backend("/gone/claude.exe", &["--print"]);
        assert_eq!(
            world.locate_as(Backend::Claude, &config).unwrap(),
            PathBuf::from(cli)
        );
    }

    #[test]
    fn a_configured_binary_that_exists_is_used_as_is() {
        let world = World::new(&["/gone/codex.exe"], &[], &[]);
        assert_eq!(
            world.locate("").unwrap(),
            PathBuf::from("/gone/codex.exe"),
            "a path the user set is never second-guessed"
        );
    }

    #[test]
    fn a_stale_store_path_falls_back_to_the_codex_home_cli() {
        let cli = "C:/u/grant/.codex/.sandbox-bin/codex.exe";
        let world = World::new(&[cli], &[cli], &[("USERPROFILE", "C:/u/grant")]);
        assert_eq!(world.locate("C:/nowhere").unwrap(), PathBuf::from(cli));
    }

    #[test]
    fn path_wins_over_the_install_directories_and_tries_every_extension() {
        let on_path = "C:/tools/codex.cmd";
        let home = "C:/u/grant/.codex/.sandbox-bin/codex.exe";
        let world = World::new(
            &[on_path, home],
            &[on_path, home],
            &[("USERPROFILE", "C:/u/grant")],
        );
        let found = world.locate("C:/tools");
        assert_eq!(found.unwrap(), PathBuf::from(on_path));
    }

    #[test]
    fn codex_home_overrides_the_default_location() {
        let cli = "D:/codex-home/.sandbox-bin/codex.exe";
        let world = World::new(
            &[cli],
            &[cli],
            &[
                ("USERPROFILE", "C:/u/grant"),
                ("CODEX_HOME", "D:/codex-home"),
            ],
        );
        assert_eq!(world.locate("").unwrap(), PathBuf::from(cli));
    }

    #[test]
    fn an_npm_global_install_is_found() {
        let cli = "C:/u/grant/AppData/Roaming/npm/codex.cmd";
        let world = World::new(&[cli], &[cli], &[("USERPROFILE", "C:/u/grant")]);
        assert_eq!(world.locate("").unwrap(), PathBuf::from(cli));
    }

    #[test]
    fn a_stub_that_does_not_take_exec_is_refused_and_named() {
        // The Store package alias is a zero-byte launcher: it exists and cannot run `codex exec`.
        let stub = "C:/u/grant/AppData/Local/Microsoft/WindowsApps/codex.exe";
        let world = World::new(&[stub], &[], &[("USERPROFILE", "C:/u/grant")]);
        let error = world
            .locate("C:/u/grant/AppData/Local/Microsoft/WindowsApps")
            .unwrap_err();
        assert!(error.contains("do not accept the arguments"), "{error}");
        assert!(
            error.replace('\\', "/").contains("WindowsApps/codex.exe"),
            "{error}"
        );
        assert!(error.contains("no exec subcommand"), "{error}");
    }

    #[test]
    fn a_working_binary_later_on_path_beats_a_refused_one() {
        let stub = "C:/stubs/codex.exe";
        let real = "C:/real/codex.exe";
        let world = World::new(&[stub, real], &[real], &[]);
        assert_eq!(
            world.locate("C:/stubs;C:/real").unwrap(),
            PathBuf::from(real)
        );
    }

    #[test]
    fn nothing_installed_says_so_and_names_the_config_key() {
        let world = World::new(&[], &[], &[("USERPROFILE", "C:/u/grant")]);
        let error = world.locate("C:/tools").unwrap_err();
        assert!(error.contains("not installed"), "{error}");
        assert!(error.contains("[backends.codex].binary"), "{error}");
    }

    #[test]
    fn the_checked_arguments_come_from_the_configured_args() {
        assert_eq!(required_args(&codex()), ["exec", "--help"]);
        assert_eq!(required_flags(&codex()), ["--sandbox", "--json"]);
        // No subcommand: a bare `--help` and the long flags the config passes.
        let claude = backend(
            "/bin/claude",
            &["--print", "--output-format", "stream-json"],
        );
        assert_eq!(required_args(&claude), ["--help"]);
        assert_eq!(required_flags(&claude), ["--print", "--output-format"]);
        // A `--flag={prompt}` argument still names a flag to check for.
        let agy = backend("/bin/agy", &["--print={prompt}"]);
        assert_eq!(required_flags(&agy), ["--print"]);
    }
}
