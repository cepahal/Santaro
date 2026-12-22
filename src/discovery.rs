use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

pub const VERSION: u8 = 1;

pub fn launcher_exe() -> std::io::Result<PathBuf> {
    if let Some(path) = env::var_os("SANTARO_LAUNCHER") {
        return Ok(PathBuf::from(path));
    }
    let me = env::current_exe()?;
    let sibling = me.with_file_name(if cfg!(windows) {
        "santaro.exe"
    } else {
        "santaro"
    });
    Ok(if sibling.is_file() { sibling } else { me })
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Command {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Http {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Service {
    pub version: u8,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp: Option<Command>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<Http>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch: Option<Command>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop: Option<Command>,
    #[serde(default)]
    pub info: Value,
}

pub fn home() -> Option<PathBuf> {
    if let Some(dir) = env::var_os("AGENTLINK_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let user = if cfg!(windows) {
        env::var_os("USERPROFILE")
    } else {
        env::var_os("HOME")
    }?;
    Some(PathBuf::from(user).join(".agentlink"))
}

fn file(dir: &Path, name: &str) -> PathBuf {
    dir.join("services").join(format!("{name}.json"))
}

pub fn read_in(dir: &Path, name: &str) -> Option<Service> {
    let text = fs::read_to_string(file(dir, name)).ok()?;
    let service: Service = serde_json::from_str(&text).ok()?;
    (service.version == VERSION && service.name == name).then_some(service)
}

pub fn read(name: &str) -> Option<Service> {
    read_in(&home()?, name)
}

pub fn write_in(dir: &Path, service: &Service) -> Result<()> {
    let path = file(dir, &service.name);
    let parent = path.parent().context("registry path has no parent")?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".{}.{}.tmp", service.name, std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut handle = options.open(&temporary)?;
    handle.write_all(&serde_json::to_vec_pretty(service)?)?;
    drop(handle);
    fs::rename(&temporary, &path)?;
    Ok(())
}

pub fn write(service: &Service) -> Result<()> {
    write_in(&home().context("home directory unavailable")?, service)
}

pub fn clear_live(name: &str) {
    let Some(dir) = home() else { return };
    let Some(mut service) = read_in(&dir, name) else {
        return;
    };
    if service.pid != Some(std::process::id()) {
        return;
    }
    service.pid = None;
    service.http = None;
    let _ = write_in(&dir, &service);
}

pub fn santaro(http: Option<Http>, state_dir: &Path) -> Result<Service> {
    let mut env_vars = BTreeMap::new();
    for key in ["SANTARO_CONFIG", "SANTARO_STATE_DIR"] {
        if let Ok(value) = env::var(key) {
            env_vars.insert(key.to_owned(), value);
        }
    }
    Ok(Service {
        version: VERSION,
        name: "santaro".to_owned(),
        pid: Some(std::process::id()),
        mcp: Some(Command {
            command: launcher_exe()?.to_string_lossy().into_owned(),
            args: Vec::new(),
            env: env_vars,
        }),
        http,
        launch: None,
        desktop: None,
        info: serde_json::json!({
            "stateDir": state_dir,
            "routes": { "events": "/v1/events", "usage": "/v1/usage", "tasks": "/v1/tasks", "claims": "/v1/claims" },
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keegan(root: &Path) -> Service {
        Service {
            version: VERSION,
            name: "keegan".into(),
            pid: None,
            mcp: None,
            http: None,
            launch: None,
            desktop: None,
            info: serde_json::json!({
                "cli": { "command": "python", "args": ["/opt/keegan/keegan.py"] },
                "projects": [{ "name": "Demo App", "root": root }],
            }),
        }
    }

    #[test]
    fn round_trips_and_rejects_other_versions() {
        let dir = tempfile::tempdir().unwrap();
        let service = keegan(Path::new("/src/app"));
        write_in(dir.path(), &service).unwrap();
        assert_eq!(read_in(dir.path(), "keegan"), Some(service.clone()));
        let mut newer = serde_json::to_value(&service).unwrap();
        newer["version"] = 2.into();
        fs::write(file(dir.path(), "keegan"), newer.to_string()).unwrap();
        assert_eq!(read_in(dir.path(), "keegan"), None);
        assert_eq!(read_in(dir.path(), "missing"), None);
    }
}
