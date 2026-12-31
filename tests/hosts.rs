#[path = "../src/hosts.rs"]
mod hosts;

use hosts::{Env, Os, desktop_invocation, install_hosts, opener, supports_apps};
use serde_json::json;
use std::{fs, path::Path, process::Command};

#[test]
fn detects_mcp_apps_in_extensions_and_experimental() {
    let ui = json!({ "mimeTypes": ["text/html;profile=mcp-app"] });
    assert!(supports_apps(
        &json!({ "extensions": { "io.modelcontextprotocol/ui": ui } })
    ));
    assert!(supports_apps(
        &json!({ "extensions": { "io.modelcontextprotocol/ui": {} } })
    ));
    assert!(supports_apps(
        &json!({ "experimental": { "io.modelcontextprotocol/ui": ui } })
    ));
    assert!(!supports_apps(&json!({})));
    assert!(!supports_apps(&json!({ "roots": {}, "sampling": {} })));
    assert!(!supports_apps(
        &json!({ "extensions": { "other/ext": {} } })
    ));
    assert!(!supports_apps(&json!({
        "extensions": { "io.modelcontextprotocol/ui": { "mimeTypes": ["text/plain"] } }
    })));
}

#[test]
fn builds_openers_per_os() {
    let url = "http://127.0.0.1:7777/?sidebar";
    let windows = opener(Os::Windows, url).unwrap();
    assert_eq!(windows.program, "cmd");
    assert_eq!(windows.args, ["/c", "start", "\"\"", url]);
    let tricky = opener(Os::Windows, "http://h/?a=1&b=2|3").unwrap();
    assert_eq!(tricky.args[3], "http://h/?a=1^&b=2^|3");
    let mac = opener(Os::Mac, url).unwrap();
    assert_eq!(
        (mac.program.as_str(), mac.args),
        ("open", vec![url.to_owned()])
    );
    let linux = opener(Os::Linux, url).unwrap();
    assert_eq!(
        (linux.program.as_str(), linux.args),
        ("xdg-open", vec![url.to_owned()])
    );
    assert!(opener(Os::Linux, "http://h/ x").is_err());
    assert!(opener(Os::Windows, "http://h/\"&calc").is_err());
}

#[test]
fn desktop_launcher_gets_the_sidebar_url() {
    let launch = desktop_invocation(
        "baton-desktop",
        &["--profile".into(), "x".into()],
        "http://u/?sidebar",
    );
    assert_eq!(launch.program, "baton-desktop");
    assert_eq!(
        launch.args,
        ["--profile", "x", "--sidebar", "http://u/?sidebar"]
    );
}

fn env(home: &Path, dry_run: bool) -> Env {
    Env {
        home: home.to_path_buf(),
        appdata: Some(home.join("AppData/Roaming")),
        localappdata: Some(home.join("AppData/Local")),
        os: Os::current(),
        exe: home.join("bin/santaro-router"),
        dry_run,
        claude: None,
    }
}

fn claude_desktop_targets(env: &Env) -> Vec<String> {
    install_hosts(env)
        .into_iter()
        .filter(|change| change.host == "Claude Desktop")
        .map(|change| change.path.to_string_lossy().replace('\\', "/"))
        .collect()
}

#[test]
fn windows_claude_desktop_is_registered_where_the_app_keeps_its_data() {
    let home = tempfile::tempdir().unwrap();
    let mut windows = env(home.path(), true);
    windows.os = Os::Windows;
    fs::create_dir_all(home.path().join("AppData/Roaming/Claude")).unwrap();
    let roaming = claude_desktop_targets(&windows);
    assert_eq!(roaming.len(), 1);
    assert!(roaming[0].ends_with("AppData/Roaming/Claude/claude_desktop_config.json"));

    fs::create_dir_all(home.path().join("AppData/Local/Claude-Data/claude_pkg")).unwrap();
    let moved = claude_desktop_targets(&windows);
    assert_eq!(moved.len(), 1);
    assert!(
        moved[0].ends_with("AppData/Local/Claude-Data/claude_pkg/claude_desktop_config.json"),
        "{moved:?}"
    );
}

fn hosts_home() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for sub in [".claude", ".codex", ".cursor"] {
        fs::create_dir_all(dir.path().join(sub)).unwrap();
    }
    dir
}

fn files(home: &Path) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, base, out);
            } else {
                out.push(
                    path.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    walk(home, home, &mut out);
    out.sort();
    out
}

#[test]
fn dry_run_writes_nothing() {
    let home = hosts_home();
    let changes = install_hosts(&env(home.path(), true));
    assert!(
        changes
            .iter()
            .any(|c| c.host == "Codex" && c.status.starts_with("created"))
    );
    assert!(files(home.path()).is_empty(), "{:?}", files(home.path()));
}

#[test]
fn installs_idempotently_without_overwriting_user_entries() {
    let home = hosts_home();
    let root = home.path();
    fs::write(
        root.join(".claude.json"),
        r#"{"zeta":1,"mcpServers":{"mine":{"command":"x"}}}"#,
    )
    .unwrap();
    fs::write(
        root.join(".cursor/mcp.json"),
        r#"{"mcpServers":{"santaro":{"command":"custom"}}}"#,
    )
    .unwrap();
    fs::write(
        root.join(".codex/config.toml"),
        "# keep me\nmodel = \"o3\"\n\n[mcp_servers.other]\ncommand = \"y\"\n",
    )
    .unwrap();
    fs::write(root.join(".codex/AGENTS.md"), "# My rules\nBe nice.\n").unwrap();

    install_hosts(&env(root, false));

    let skill = fs::read_to_string(root.join(".claude/skills/build-with-baton/SKILL.md")).unwrap();
    assert!(skill.starts_with("---\nname: build-with-baton\n") && skill.contains("open_baton"));
    assert!(skill.contains("description: \"Use when"), "{skill}");
    assert!(skill.contains("route_task") && skill.contains("run_local") && skill.contains("baton"));
    assert!(
        root.join(".codex/skills/build-with-baton/SKILL.md")
            .is_file()
    );
    let rule = fs::read_to_string(root.join(".cursor/rules/build-with-baton.mdc")).unwrap();
    assert!(rule.contains("alwaysApply: false"));

    assert_eq!(
        fs::read_to_string(root.join(".claude.json")).unwrap(),
        r#"{"zeta":1,"mcpServers":{"mine":{"command":"x"}}}"#
    );
    let cursor = fs::read_to_string(root.join(".cursor/mcp.json")).unwrap();
    assert!(cursor.contains("custom") && !cursor.contains("santaro-router"));

    let codex = fs::read_to_string(root.join(".codex/config.toml")).unwrap();
    assert!(codex.starts_with("# keep me\n") && codex.contains("[mcp_servers.other]"));
    let table: toml::Table = toml::from_str(&codex).unwrap();
    assert!(
        table["mcp_servers"]["santaro"]["command"]
            .as_str()
            .unwrap()
            .contains("santaro-router")
    );
    let agents = fs::read_to_string(root.join(".codex/AGENTS.md")).unwrap();
    assert!(
        agents.starts_with("# My rules\nBe nice.\n")
            && agents.contains("santaro:build-with-baton:start")
    );

    let all = files(root);
    assert!(
        !all.iter()
            .any(|f| f.starts_with(".claude.json") && f != ".claude.json"),
        "{all:?}"
    );
    assert!(
        all.iter()
            .any(|f| f.starts_with(".codex/AGENTS.md.santaro-bak-")),
        "{all:?}"
    );

    let before: Vec<_> = all
        .iter()
        .map(|f| (f.clone(), fs::read(root.join(f)).unwrap()))
        .collect();
    let again = install_hosts(&env(root, false));
    assert!(
        again
            .iter()
            .all(|c| c.status.starts_with("unchanged") || c.status.starts_with("skipped")),
        "{again:?}"
    );
    let after: Vec<_> = files(root)
        .iter()
        .map(|f| (f.clone(), fs::read(root.join(f)).unwrap()))
        .collect();
    assert_eq!(before, after);
}

#[test]
fn leaves_unparseable_configs_alone() {
    let home = hosts_home();
    fs::write(home.path().join(".cursor/mcp.json"), "{ not json").unwrap();
    let changes = install_hosts(&env(home.path(), false));
    let cursor = changes
        .iter()
        .find(|c| c.path.ends_with("mcp.json"))
        .unwrap();
    assert!(cursor.status.starts_with("skipped"), "{cursor:?}");
    assert_eq!(
        fs::read_to_string(home.path().join(".cursor/mcp.json")).unwrap(),
        "{ not json"
    );
}

#[test]
fn cli_install_hosts_uses_the_home_environment_only() {
    let home = hosts_home();
    let desktop = home.path().join("AppData/Local/Claude-Data/claude_test");
    fs::create_dir_all(&desktop).unwrap();
    let run = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_santaro-router"))
            .arg("install-hosts")
            .args(args)
            .env("USERPROFILE", home.path())
            .env("HOME", home.path())
            .env("APPDATA", home.path().join("AppData/Roaming"))
            .env("LOCALAPPDATA", home.path().join("AppData/Local"))
            .env("PATH", "")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    assert!(run(&["--dry-run"]).contains("[dry run]"));
    assert!(files(home.path()).is_empty());
    run(&[]);
    assert!(
        home.path()
            .join(".cursor/rules/build-with-baton.mdc")
            .is_file()
    );
    if cfg!(windows) {
        assert!(desktop.join("claude_desktop_config.json").is_file());
    }
}

#[test]
fn a_server_registered_under_another_casing_is_not_added_twice() {
    let json = r#"{"mcpServers":{"Santaro":{"command":"old"}}}"#;
    assert!(
        hosts::json_with_server(Some(json), json!({ "command": "new" }))
            .unwrap()
            .is_none()
    );
    let toml = "[mcp_servers.Santaro]\ncommand = \"old\"\n";
    assert!(
        hosts::toml_with_server(Some(toml), Path::new("new"))
            .unwrap()
            .is_none()
    );
}

fn frontmatter(text: &str) -> Vec<String> {
    let rest = text.strip_prefix("---\n").unwrap();
    rest[..rest.find("\n---\n").unwrap()]
        .lines()
        .map(str::to_owned)
        .collect()
}

#[test]
fn codex_skill_has_single_line_name_and_description() {
    let home = hosts_home();
    install_hosts(&env(home.path(), false));
    let text =
        fs::read_to_string(home.path().join(".codex/skills/build-with-baton/SKILL.md")).unwrap();
    let lines = frontmatter(&text);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0], "name: build-with-baton");
    let description = lines[1].strip_prefix("description: ").unwrap();
    let parsed: String = serde_json::from_str(description).unwrap();
    assert!(parsed.contains("with Baton") && parsed.len() <= 500);
    assert!(home.path().join(".codex/AGENTS.md").is_file());
}

fn fake_claude(dir: &Path) -> std::path::PathBuf {
    let (name, body) = if cfg!(windows) {
        (
            "claude.cmd",
            "@echo off\r\necho %* >> \"%~dp0calls.log\"\r\nif \"%2\"==\"get\" (\r\n if exist \"%~dp0registered\" (exit /b 0) else (exit /b 1)\r\n)\r\necho.> \"%~dp0registered\"\r\n",
        )
    } else {
        (
            "claude",
            "#!/bin/sh\nd=$(dirname \"$0\")\necho \"$@\" >> \"$d/calls.log\"\nif [ \"$2\" = get ]; then [ -f \"$d/registered\" ]; exit $?; fi\ntouch \"$d/registered\"\n",
        )
    };
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

#[test]
fn claude_code_is_registered_through_the_cli_only_when_missing() {
    let home = hosts_home();
    let bin = tempfile::tempdir().unwrap();
    let state = r#"{"oauthAccount":{"token":"secret"}}"#;
    fs::write(home.path().join(".claude.json"), state).unwrap();
    let mut e = env(home.path(), false);
    e.claude = Some(fake_claude(bin.path()));

    let first = install_hosts(&e);
    let code = first
        .iter()
        .find(|c| c.path.ends_with(".claude.json"))
        .unwrap();
    assert!(code.status.starts_with("added via claude CLI"), "{code:?}");
    let calls = fs::read_to_string(bin.path().join("calls.log")).unwrap();
    assert!(calls.contains("mcp get santaro"), "{calls}");
    assert!(calls.contains("mcp add --scope user santaro --"), "{calls}");
    assert!(calls.contains("santaro-router"), "{calls}");

    let second = install_hosts(&e);
    let code = second
        .iter()
        .find(|c| c.path.ends_with(".claude.json"))
        .unwrap();
    assert!(code.status.starts_with("unchanged"), "{code:?}");
    let calls = fs::read_to_string(bin.path().join("calls.log")).unwrap();
    assert_eq!(calls.matches("mcp add").count(), 1, "{calls}");

    assert_eq!(
        fs::read_to_string(home.path().join(".claude.json")).unwrap(),
        state
    );
    assert!(
        !files(home.path())
            .iter()
            .any(|f| f.contains(".claude.json."))
    );
}

#[test]
fn claude_code_without_cli_prints_the_manual_command() {
    let home = hosts_home();
    let changes = install_hosts(&env(home.path(), false));
    let code = changes
        .iter()
        .find(|c| c.path.ends_with(".claude.json"))
        .unwrap();
    assert!(
        code.status.starts_with("skipped: claude CLI not found")
            && code
                .status
                .contains("claude mcp add --scope user santaro --"),
        "{code:?}"
    );
    assert!(!home.path().join(".claude.json").exists());
}

#[test]
fn backups_are_private_and_pruned_to_the_newest_three() {
    let home = hosts_home();
    let config = home.path().join(".cursor/mcp.json");
    fs::write(&config, r#"{"mcpServers":{}}"#).unwrap();
    for stamp in [100, 200, 300, 400, 500] {
        fs::write(
            home.path()
                .join(format!(".cursor/mcp.json.santaro-bak-{stamp}")),
            "{}",
        )
        .unwrap();
    }
    install_hosts(&env(home.path(), false));
    let backups: Vec<_> = files(home.path())
        .into_iter()
        .filter(|f| f.starts_with(".cursor/mcp.json.santaro-bak-"))
        .collect();
    assert_eq!(backups.len(), 3, "{backups:?}");
    assert!(
        !backups
            .iter()
            .any(|f| f.ends_with("-100") || f.ends_with("-200"))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let new = backups
            .iter()
            .find(|f| !["-300", "-400", "-500"].iter().any(|old| f.ends_with(old)))
            .unwrap();
        let mode = fs::metadata(home.path().join(new))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn codex_toml_edit_keeps_comments_and_layout() {
    let home = hosts_home();
    let original = "# top\nmodel = \"o3\"   # inline\n\n[mcp_servers.other]\ncommand = \"y\"\n\n[tui]\n# trailing\n";
    fs::write(home.path().join(".codex/config.toml"), original).unwrap();
    install_hosts(&env(home.path(), false));
    let after = fs::read_to_string(home.path().join(".codex/config.toml")).unwrap();
    let mut rest = after.as_str();
    for line in original.lines().filter(|l| !l.is_empty()) {
        let at = rest
            .find(line)
            .unwrap_or_else(|| panic!("lost {line:?} in {after}"));
        rest = &rest[at + line.len()..];
    }
    assert!(after.contains("[mcp_servers.santaro]"), "{after}");
}
