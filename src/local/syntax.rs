use anyhow::{Result, bail};
use std::{
    io::Write,
    path::Path,
    process::{Command, Output},
};

const SCRIPT_CHECK: &str = "const fs=require('node:fs');const {stripTypeScriptTypes}=require('node:module');stripTypeScriptTypes(fs.readFileSync(process.argv[1],'utf8'),{mode:'transform'})";
const PYTHON_CHECK: &str = "import sys;compile(open(sys.argv[1],'rb').read(),sys.argv[1],'exec')";
const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

pub fn check(path: &Path, text: &str) -> Result<Option<String>> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if !matches!(extension.as_str(), "md" | "mdx" | "txt") && text.trim_start().starts_with("```") {
        bail!("the file starts with a Markdown code fence; save the code without it");
    }
    let (program, args): (&str, &[&str]) = match extension.as_str() {
        "json" if !path.ends_with("tsconfig.json") => {
            serde_json::from_str::<serde_json::Value>(text)?;
            return Ok(None);
        }
        "py" => (PYTHON, &["-I", "-c", PYTHON_CHECK]),
        "js" | "mjs" | "cjs" => ("node", &["--check"]),
        "ts" | "mts" | "cts" => ("node", &["-e", SCRIPT_CHECK]),
        _ => return Ok(None),
    };
    check_with(program, args, &extension, text)
}

fn run_checker(
    program: &str,
    args: &[&str],
    extension: &str,
    text: &str,
) -> Result<Option<Output>> {
    let mut copy = tempfile::Builder::new()
        .suffix(&format!(".{extension}"))
        .tempfile()?;
    copy.write_all(text.as_bytes())?;
    let copy = copy.into_temp_path();
    Ok(Command::new(program).args(args).arg(&*copy).output().ok())
}

fn check_with(program: &str, args: &[&str], extension: &str, text: &str) -> Result<Option<String>> {
    let Some(output) = run_checker(program, args, extension, text)? else {
        return Ok(Some(format!(
            "Syntax not checked: {program} did not start."
        )));
    };
    if output.status.success() {
        return Ok(None);
    }
    if !run_checker(program, args, extension, "")?.is_some_and(|empty| empty.status.success()) {
        return Ok(Some(format!(
            "Syntax not checked: {program} cannot run its check on this computer."
        )));
    }
    let error = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = error
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.trim_start().starts_with("at "))
        .collect();
    bail!("{}", lines[lines.len().saturating_sub(12)..].join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_working_code_and_refuses_broken_code() {
        for (name, good, bad) in [
            ("a.json", "{\"a\":1}", "{\"a\":1,}"),
            ("a.py", "def f():\n    return 1\n", "def f(:\n"),
            ("a.js", "const a = 1;\n", "```js\nconst a = 1;\n```\n"),
            (
                "a.ts",
                "enum A { B }\nconst a: number = 1;\n",
                "const a: number = ;\n",
            ),
        ] {
            check(Path::new(name), good).unwrap();
            assert!(check(Path::new(name), bad).is_err(), "{name}");
        }
        check(Path::new("notes.md"), "```").unwrap();
    }

    #[test]
    fn a_machine_without_a_working_checker_can_still_save_code() {
        let missing = check_with("santaro-no-such-program", &[], "py", "def f(:\n").unwrap();
        assert_eq!(
            missing.as_deref(),
            Some("Syntax not checked: santaro-no-such-program did not start.")
        );
        let unusable = check_with("node", &["-e", "process.exit(9)"], "py", "x = 1\n").unwrap();
        assert_eq!(
            unusable.as_deref(),
            Some("Syntax not checked: node cannot run its check on this computer.")
        );
    }
}
