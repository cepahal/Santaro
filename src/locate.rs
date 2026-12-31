use crate::config::{Backend, BackendConfig};
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::Command,
    sync::{Mutex, PoisonError},
    time::SystemTime,
};

pub struct Probe<'a> {
    pub path: &'a OsStr,
    pub var: &'a dyn Fn(&str) -> Option<OsString>,
    pub is_file: &'a dyn Fn(&Path) -> bool,
    pub store_packages: &'a dyn Fn() -> Vec<PathBuf>,
    pub subdirs: &'a dyn Fn(&Path) -> Vec<PathBuf>,
    pub target: &'a dyn Fn(&Path) -> PathBuf,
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

fn known_homes(model: Backend, probe: &Probe) -> Vec<PathBuf> {
    let name = model.name();
    let mut dirs = Vec::new();
    if model == Backend::Codex {
        let codex = probe.dir("CODEX_HOME", ".codex");
        if cfg!(windows) {
            dirs.extend(codex_store_resources(probe));
        }
        if let Some(codex) = &codex {
            dirs.push(codex.join("packages/standalone/current/bin"));
            dirs.push(codex.join("packages/standalone/current"));
        }
        if cfg!(windows) {
            dirs.extend(codex_windows_installs(probe));
        }
        if let Some(codex) = &codex {
            dirs.push(codex.join(".sandbox-bin"));
            dirs.push(codex.join("plugins/.plugin-appserver"));
        }
    }
    if model == Backend::Agy
        && cfg!(windows)
        && let Some(local) = probe.dir("LOCALAPPDATA", "AppData/Local")
    {
        dirs.push(local.join("agy/bin"));
    }
    if model == Backend::Claude
        && let Some(home) = probe.home()
    {
        dirs.push(home.join(".claude/local"));
    }
    if let Some(home) = probe.home() {
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join("bin"));
    }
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

fn codex_store_resources(probe: &Probe) -> Vec<PathBuf> {
    let mut packages: Vec<(Vec<u64>, PathBuf)> = (probe.store_packages)()
        .into_iter()
        .filter_map(|dir| {
            let name = dir.file_name()?.to_str()?.to_lowercase();
            let version = name
                .strip_prefix("openai.codex_")?
                .split('_')
                .next()?
                .to_owned();
            let parts = version
                .split('.')
                .map(str::parse)
                .collect::<Result<Vec<u64>, _>>()
                .ok()?;
            Some((parts, dir.join("app").join("resources")))
        })
        .collect();
    packages.sort_by(|a, b| b.0.cmp(&a.0));
    packages.into_iter().map(|(_, dir)| dir).collect()
}

fn codex_windows_installs(probe: &Probe) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = (probe.var)("CODEX_INSTALL_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .collect();
    if let Some(local) = probe.dir("LOCALAPPDATA", "AppData/Local") {
        dirs.push(local.join("Programs/OpenAI/Codex/bin"));
        dirs.extend((probe.subdirs)(&local.join("OpenAI/Codex/bin")));
    }
    dirs
}

fn newest_subdirs(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok().filter(std::fs::Metadata::is_dir)?;
            Some((
                meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                entry.path(),
            ))
        })
        .collect();
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, path)| path).collect()
}

const PACKAGES_KEY: &str = r"HKCU\Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages";

fn registered_codex_packages() -> Vec<PathBuf> {
    let Some(windows) = std::env::var_os("SystemRoot").filter(|_| cfg!(windows)) else {
        return Vec::new();
    };
    if std::env::var_os("SANTARO_CODEX_STORE_LOOKUP").is_some_and(|value| value == "off") {
        return Vec::new();
    }
    let output = Command::new(PathBuf::from(windows).join("System32").join("reg.exe"))
        .args(["query", PACKAGES_KEY, "/s", "/f", "OpenAI.Codex_", "/d"])
        .output();
    match output {
        Ok(output) if output.status.success() => {
            parse_package_roots(&String::from_utf8_lossy(&output.stdout))
        }
        Ok(output) if output.status.code() == Some(1) => Vec::new(),
        Ok(output) => {
            tracing::warn!(status = %output.status, "Could not look up the Codex Store app");
            Vec::new()
        }
        Err(error) => {
            tracing::warn!(%error, "Could not look up the Codex Store app");
            Vec::new()
        }
    }
}

fn parse_package_roots(output: &str) -> Vec<PathBuf> {
    output
        .lines()
        .filter_map(|line| {
            let value = line.trim().strip_prefix("PackageRootFolder")?.trim_start();
            Some(PathBuf::from(value.strip_prefix("REG_SZ")?.trim()))
        })
        .collect()
}

fn launch_target(model: Backend, binary: &Path, probe: &Probe) -> PathBuf {
    let native = binary
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("codex.exe"));
    let alias = binary
        .parent()
        .and_then(Path::file_name)
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("WindowsApps"));
    if model == Backend::Codex && native && !alias {
        (probe.target)(binary)
    } else {
        binary.to_path_buf()
    }
}

fn shim_target(text: &str) -> Option<PathBuf> {
    let value = text.lines().find_map(|line| {
        line.trim()
            .strip_prefix("path")?
            .trim_start()
            .strip_prefix('=')
    })?;
    Some(PathBuf::from(value.trim().trim_matches('"')))
}

fn follow_target(binary: &Path) -> PathBuf {
    let pointed = std::fs::read_to_string(binary.with_extension("shim"))
        .ok()
        .and_then(|text| shim_target(&text))
        .unwrap_or_else(|| binary.to_path_buf());
    let linked =
        std::fs::symlink_metadata(&pointed).is_ok_and(|meta| meta.file_type().is_symlink());
    match std::fs::canonicalize(&pointed) {
        Ok(real) if linked => match real.to_str().and_then(|text| text.strip_prefix(r"\\?\")) {
            Some(plain) => PathBuf::from(plain),
            None => real,
        },
        _ => pointed,
    }
}

enum Bundle {
    Complete,
    Partial,
    Bare(String),
}

fn bundle_of(model: Backend, binary: &Path, probe: &Probe) -> Bundle {
    let native = binary
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.eq_ignore_ascii_case("codex.exe"));
    let Some(dir) = binary.parent() else {
        return Bundle::Complete;
    };
    if model != Backend::Codex || !cfg!(windows) || !native {
        return Bundle::Complete;
    }
    let host = (probe.is_file)(&dir.join("codex-code-mode-host.exe"));
    let real = (probe.target)(dir);
    let runner = [
        Some(dir.to_path_buf()),
        Some(dir.join("codex-resources")),
        real.parent().map(|above| above.join("codex-resources")),
    ]
    .into_iter()
    .flatten()
    .any(|folder| (probe.is_file)(&folder.join("codex-command-runner.exe")));
    match (host, runner) {
        (true, true) => Bundle::Complete,
        (false, false) => Bundle::Bare(
            "codex-code-mode-host.exe and codex-command-runner.exe not beside it".to_owned(),
        ),
        _ => Bundle::Partial,
    }
}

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

fn required_flags(config: &BackendConfig) -> Vec<String> {
    config
        .args
        .iter()
        .filter_map(|arg| arg.split('=').next())
        .filter(|flag| flag.starts_with("--") && flag.len() > 2)
        .map(str::to_owned)
        .collect()
}

pub fn locate(
    model: Backend,
    config: &BackendConfig,
    probe: &Probe,
) -> std::result::Result<PathBuf, String> {
    let mut refused = Vec::new();
    if config.binary != Path::new("auto") && (probe.is_file)(&config.binary) {
        let binary = launch_target(model, &config.binary, probe);
        match bundle_of(model, &binary, probe) {
            Bundle::Complete | Bundle::Partial => return Ok(binary),
            Bundle::Bare(reason) => {
                refused.push(format!("{} ({reason})", config.binary.display()));
            }
        }
    }
    let chosen = (probe.var)("BATON_CODEX_BINARY").filter(|value| !value.is_empty());
    if model == Backend::Codex
        && let Some(chosen) = chosen.map(PathBuf::from)
    {
        if !(probe.is_file)(&chosen) {
            return Err(format!(
                "BATON_CODEX_BINARY does not exist: {}",
                chosen.display()
            ));
        }
        let binary = launch_target(model, &chosen, probe);
        return match bundle_of(model, &binary, probe) {
            Bundle::Complete | Bundle::Partial => Ok(binary),
            Bundle::Bare(reason) => Err(format!(
                "BATON_CODEX_BINARY is unusable: {} ({reason})",
                chosen.display()
            )),
        };
    }
    let name = model.name();
    let searched: Vec<PathBuf> = std::env::split_paths(probe.path)
        .chain(known_homes(model, probe))
        .flat_map(|dir| named(&dir, name))
        .collect();
    let mut partial = None;
    for candidate in searched.iter().filter(|path| (probe.is_file)(path)) {
        let candidate = launch_target(model, candidate, probe);
        let bundle = bundle_of(model, &candidate, probe);
        if let Bundle::Bare(reason) = &bundle {
            refused.push(format!("{} ({reason})", candidate.display()));
            continue;
        }
        if let Some(reason) = (probe.rejects)(&candidate, &required_args(config)) {
            refused.push(format!("{} ({reason})", candidate.display()));
        } else if matches!(bundle, Bundle::Complete) {
            return Ok(candidate);
        } else {
            partial.get_or_insert(candidate);
        }
    }
    partial.ok_or_else(|| unavailable(model, config, &refused))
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
        "{name}'s configured binary {configured} is missing or unusable, and the `{name}` executables Santaro found do not accept the arguments the config launches it with: {}. Set [backends.{name}].binary to a CLI build that does.",
        refused.join("; ")
    )
}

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
    let help = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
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

pub type Resolved = std::result::Result<PathBuf, String>;

pub fn resolve(config: &crate::config::Config, child_path: &OsStr, model: Backend) -> Resolved {
    let var = |key: &str| std::env::var_os(key);
    let is_file = |path: &Path| path.is_file();
    let backend = config.backend(model);
    let flags = required_flags(backend);
    let rejects = |binary: &Path, args: &[String]| probe_command(binary, args, flags.as_slice());
    let probe = Probe {
        path: child_path,
        var: &var,
        is_file: &is_file,
        store_packages: &registered_codex_packages,
        subdirs: &newest_subdirs,
        target: &follow_target,
        rejects: &rejects,
    };
    locate(model, backend, &probe)
}

pub fn resolve_all(config: &crate::config::Config, child_path: &OsStr) -> Vec<(Backend, Resolved)> {
    config
        .models()
        .into_iter()
        .filter(|model| *model != Backend::Ollama)
        .map(|model| (model, resolve(config, child_path, model)))
        .collect()
}

pub struct Found(Mutex<HashMap<Backend, Resolved>>);

impl Found {
    pub fn new(all: Vec<(Backend, Resolved)>) -> Self {
        Self(Mutex::new(all.into_iter().collect()))
    }

    fn known(&self, model: Backend) -> Option<Resolved> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&model)
            .cloned()
    }

    pub fn current(&self, model: Backend, find: impl FnOnce() -> Resolved) -> Resolved {
        match self.known(model) {
            Some(Ok(path)) if path.is_file() => Ok(path),
            Some(_) => self.rescan(model, find),
            None => Err("this backend is not configured".to_owned()),
        }
    }

    pub fn rescan(&self, model: Backend, find: impl FnOnce() -> Resolved) -> Resolved {
        let found = find();
        if let Ok(path) = &found
            && self.known(model).as_ref() != Some(&found)
        {
            tracing::info!(backend = model.name(), path = %path.display(), "Backend moved; using the one found now");
        }
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(model, found.clone());
        found
    }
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
        working: HashSet<String>,
        links: Vec<(String, String)>,
    }

    fn bundle(cli: &str) -> Vec<String> {
        let dir = cli.rsplit_once('/').map_or("", |(dir, _)| dir);
        vec![
            cli.to_owned(),
            format!("{dir}/codex-code-mode-host.exe"),
            format!("{dir}/codex-command-runner.exe"),
        ]
    }

    fn refs(files: &[String]) -> Vec<&str> {
        files.iter().map(String::as_str).collect()
    }

    const ROOT: &str = if cfg!(windows) { "C:" } else { "/c" };
    const HOME: &str = if cfg!(windows) {
        "C:/u/grant"
    } else {
        "/c/u/grant"
    };
    const HOMED: &[(&str, &str)] = &[("USERPROFILE", HOME), ("HOME", HOME)];

    fn program(path: &str) -> String {
        let extension = if cfg!(windows) { ".exe" } else { "" };
        format!("{ROOT}/{path}{extension}")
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
                links: Vec::new(),
            }
        }

        fn target(&self, binary: &Path) -> PathBuf {
            let key = binary.to_string_lossy().replace('\\', "/").to_lowercase();
            self.links
                .iter()
                .find(|(from, _)| *from == key)
                .map_or_else(|| binary.to_path_buf(), |(_, to)| PathBuf::from(to))
        }

        fn store_packages(&self) -> Vec<PathBuf> {
            let prefix = "c:/program files/windowsapps/";
            let mut found: Vec<PathBuf> = self
                .files
                .iter()
                .filter_map(|file| file.strip_prefix(prefix))
                .filter_map(|rest| rest.split('/').next())
                .map(|child| PathBuf::from(format!("{prefix}{child}")))
                .collect();
            found.sort();
            found.dedup();
            found
        }

        fn subdirs(&self, dir: &Path) -> Vec<PathBuf> {
            let prefix = format!(
                "{}/",
                dir.to_string_lossy().replace('\\', "/").to_lowercase()
            );
            let mut found: Vec<PathBuf> = self
                .files
                .iter()
                .filter_map(|file| file.strip_prefix(&prefix))
                .filter_map(|rest| rest.split_once('/'))
                .map(|(child, _)| PathBuf::from(format!("{prefix}{child}")))
                .collect();
            found.sort_by(|a, b| b.cmp(a));
            found.dedup();
            found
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
            let store_packages = || self.store_packages();
            let probe = Probe {
                path: OsStr::new(path),
                var: &var,
                is_file: &is_file,
                store_packages: &store_packages,
                subdirs: &|dir: &Path| self.subdirs(dir),
                target: &|binary: &Path| self.target(binary),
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
            let store_packages = || self.store_packages();
            let probe = Probe {
                path: OsStr::new(""),
                var: &var,
                is_file: &is_file,
                store_packages: &store_packages,
                subdirs: &|dir: &Path| self.subdirs(dir),
                target: &|binary: &Path| self.target(binary),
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
        let files = bundle("/gone/codex.exe");
        let world = World::new(&refs(&files), &[], &[]);
        assert_eq!(
            world.locate("").unwrap(),
            PathBuf::from("/gone/codex.exe"),
            "a path the user set is never second-guessed"
        );
    }

    #[test]
    fn a_stale_store_path_falls_back_to_the_codex_home_cli() {
        let cli = program("u/grant/.codex/.sandbox-bin/codex");
        let files = bundle(&cli);
        let world = World::new(&refs(&files), &[&cli], HOMED);
        let found = world.locate(&format!("{ROOT}/nowhere"));
        assert_eq!(found.unwrap(), PathBuf::from(cli));
    }

    #[test]
    fn path_wins_over_the_install_directories_and_tries_every_extension() {
        let on_path = if cfg!(windows) {
            "C:/tools/codex.cmd"
        } else {
            "/c/tools/codex"
        };
        let installed = program("u/grant/.codex/.sandbox-bin/codex");
        let mut files = bundle(on_path);
        files.extend(bundle(&installed));
        let world = World::new(&refs(&files), &[on_path, &installed], HOMED);
        let found = world.locate(&format!("{ROOT}/tools"));
        assert_eq!(found.unwrap(), PathBuf::from(on_path));
    }

    #[test]
    fn codex_home_overrides_the_default_location() {
        let cli = program("d/codex-home/.sandbox-bin/codex");
        let codex_home = format!("{ROOT}/d/codex-home");
        let files = bundle(&cli);
        let mut vars = HOMED.to_vec();
        vars.push(("CODEX_HOME", &codex_home));
        let world = World::new(&refs(&files), &[&cli], &vars);
        assert_eq!(world.locate("").unwrap(), PathBuf::from(cli));
    }

    #[test]
    fn an_npm_global_install_is_found() {
        let cli = if cfg!(windows) {
            "C:/u/grant/AppData/Roaming/npm/codex.cmd"
        } else {
            "/c/u/grant/.npm-global/bin/codex"
        };
        let files = bundle(cli);
        let world = World::new(&refs(&files), &[cli], HOMED);
        assert_eq!(world.locate("").unwrap(), PathBuf::from(cli));
    }

    #[test]
    fn a_stub_that_does_not_take_exec_is_refused_and_named() {
        let stub = program("u/grant/AppData/Local/Microsoft/WindowsApps/codex");
        let files = bundle(&stub);
        let world = World::new(&refs(&files), &[], HOMED);
        let folder = format!("{HOME}/AppData/Local/Microsoft/WindowsApps");
        let error = world.locate(&folder).unwrap_err();
        assert!(error.contains("do not accept the arguments"), "{error}");
        assert!(error.replace('\\', "/").contains(&stub), "{error}");
        assert!(error.contains("no exec subcommand"), "{error}");
    }

    #[test]
    fn a_working_binary_later_on_path_beats_a_refused_one() {
        let stub = program("stubs/codex");
        let real = program("real/codex");
        let mut files = bundle(&stub);
        files.extend(bundle(&real));
        let world = World::new(&refs(&files), &[&real], &[]);
        let folders = [format!("{ROOT}/stubs"), format!("{ROOT}/real")];
        let path = std::env::join_paths(folders).unwrap();
        let found = world.locate(path.to_str().unwrap());
        assert_eq!(found.unwrap(), PathBuf::from(real));
    }

    #[cfg(windows)]
    #[test]
    fn a_codex_copied_without_its_helpers_is_refused_for_the_store_bundle() {
        let lone = "C:/u/grant/.codex/.sandbox-bin/codex.exe";
        let old = "C:/Program Files/WindowsApps/OpenAI.Codex_26.1209.4107.0_x64__2p2nqsd0c76g0/app/resources/codex.exe";
        let new = "C:/Program Files/WindowsApps/OpenAI.Codex_26.1215.5372.0_x64__2p2nqsd0c76g0/app/resources/codex.exe";
        let mut files = vec![lone.to_owned()];
        files.extend(bundle(old));
        files.extend(bundle(new));
        let world = World::new(
            &refs(&files),
            &[lone, old, new],
            &[("USERPROFILE", "C:/u/grant")],
        );
        let found = world.locate("").unwrap();
        assert_eq!(
            found.to_string_lossy().replace('\\', "/").to_lowercase(),
            new.to_lowercase(),
            "the newest complete Store bundle wins"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_lone_codex_is_refused_and_the_reason_names_the_missing_helper() {
        let lone = "C:/u/grant/.codex/.sandbox-bin/codex.exe";
        let world = World::new(&[lone], &[lone], &[("USERPROFILE", "C:/u/grant")]);
        let error = world.locate("").unwrap_err();
        assert!(error.contains("codex-code-mode-host.exe"), "{error}");
    }

    #[test]
    fn store_folders_are_read_from_reg_query_output() {
        let folder = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1215.8310.0_x64__abc";
        let output = format!(
            "\r\nHKEY_CURRENT_USER\\Software\\X\r\n    PackageRootFolder    REG_SZ    {folder}\r\n\r\nEnd of search: 1 match(es) found.\r\n"
        );
        assert_eq!(parse_package_roots(&output), [PathBuf::from(folder)]);
    }

    #[cfg(windows)]
    #[test]
    fn a_link_is_followed_to_the_folder_with_the_helpers() {
        let link = "C:/links/codex.exe";
        let real = "E:/apps/codex/codex.exe";
        let mut files = vec![link.to_owned()];
        files.extend(bundle(real));
        let mut world = World::new(&refs(&files), &[real], &[]);
        world.links.push((link.to_lowercase(), real.to_owned()));
        assert_eq!(world.locate("C:/links").unwrap(), PathBuf::from(real));
    }

    #[cfg(windows)]
    #[test]
    fn the_named_binary_is_used_from_any_folder_and_never_replaced() {
        let named = "D:/anywhere/cx/codex.exe";
        let files = bundle(named);
        let vars = [("BATON_CODEX_BINARY", named)];
        let world = World::new(&refs(&files), &[], &vars);
        assert_eq!(world.locate("").unwrap(), PathBuf::from(named));
        let lone = World::new(&[named], &[named], &vars);
        let error = lone.locate("").unwrap_err();
        assert!(error.contains("BATON_CODEX_BINARY is unusable"), "{error}");
    }

    #[cfg(windows)]
    #[test]
    fn an_update_that_moves_codex_to_a_new_folder_is_found() {
        let bins = "C:/u/grant/AppData/Local/OpenAI/Codex/bin";
        let new = format!("{bins}/b-129/codex.exe");
        let mut files = bundle(&new);
        files.push(format!("{bins}/a-128/rg.exe"));
        let world = World::new(&refs(&files), &[&new], &[("USERPROFILE", "C:/u/grant")]);
        let found = world.locate("").unwrap();
        assert_eq!(
            found.to_string_lossy().replace('\\', "/").to_lowercase(),
            new.to_lowercase()
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_standalone_install_keeps_its_runner_beside_the_bin_folder() {
        let shown = "C:/u/grant/AppData/Local/Programs/OpenAI/Codex/bin";
        let release = "C:/u/grant/.codex/packages/standalone/releases/0.129.0";
        let cli = format!("{shown}/codex.exe");
        let files = [
            cli.clone(),
            format!("{shown}/codex-code-mode-host.exe"),
            format!("{release}/codex-resources/codex-command-runner.exe"),
        ];
        let store =
            "C:/Program Files/WindowsApps/OpenAI.Codex_1.0.0.0_x64__abc/app/resources/codex.exe";
        let mut all = files.to_vec();
        all.extend(bundle(store));
        let mut world = World::new(&refs(&all), &[&cli, store], &[]);
        world
            .links
            .push((shown.to_lowercase(), format!("{release}/bin")));
        assert_eq!(
            world.locate(shown).unwrap(),
            Path::new(shown).join("codex.exe")
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_release_with_one_helper_is_used_unless_a_complete_one_exists() {
        let old = "C:/old/codex.exe";
        let one = [old.to_owned(), "C:/old/codex-command-runner.exe".to_owned()];
        let alone = World::new(&refs(&one), &[old], &[]);
        assert_eq!(
            alone.locate("C:/old").unwrap(),
            Path::new("C:/old").join("codex.exe")
        );
        let full = "C:/full/codex.exe";
        let mut files = one.to_vec();
        files.extend(bundle(full));
        let both = World::new(&refs(&files), &[old, full], &[]);
        assert_eq!(
            both.locate("C:/old;C:/full").unwrap(),
            Path::new("C:/full").join("codex.exe")
        );
    }

    #[test]
    fn a_path_that_disappears_is_looked_up_again() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("codex-128");
        let new = dir.path().join("codex-129");
        std::fs::write(&old, "").unwrap();
        let found = Found::new(vec![(Backend::Codex, Ok(old.clone()))]);
        let find = || Ok(new.clone());
        assert_eq!(found.current(Backend::Codex, find), Ok(old.clone()));
        std::fs::remove_file(&old).unwrap();
        assert_eq!(found.current(Backend::Codex, find), Ok(new.clone()));
        assert!(found.current(Backend::Claude, find).is_err());
    }

    #[test]
    fn a_scoop_shim_names_its_program() {
        assert_eq!(
            shim_target("path = \"C:\\apps\\codex.exe\"\r\n"),
            Some(PathBuf::from("C:\\apps\\codex.exe"))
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
        let claude = backend(
            "/bin/claude",
            &["--print", "--output-format", "stream-json"],
        );
        assert_eq!(required_args(&claude), ["--help"]);
        assert_eq!(required_flags(&claude), ["--print", "--output-format"]);
        let agy = backend("/bin/agy", &["--print={prompt}"]);
        assert_eq!(required_flags(&agy), ["--print"]);
    }
}
