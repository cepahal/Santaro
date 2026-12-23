use anyhow::{Context, Result, bail};
use std::{io::Write, path::Path, process::Command};

const SCRIPT_CHECK: &str = "const fs=require('node:fs');const {stripTypeScriptTypes}=require('node:module');stripTypeScriptTypes(fs.readFileSync(process.argv[1],'utf8'),{mode:'transform'})";
const PYTHON_CHECK: &str = "import sys;compile(open(sys.argv[1],'rb').read(),sys.argv[1],'exec')";
const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

pub fn check(path: &Path, text: &str) -> Result<()> {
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
            return Ok(());
        }
        "py" => (PYTHON, &["-I", "-c", PYTHON_CHECK]),
        "js" | "mjs" | "cjs" => ("node", &["--check"]),
        "ts" | "mts" | "cts" => ("node", &["-e", SCRIPT_CHECK]),
        _ => return Ok(()),
    };
    let mut copy = tempfile::Builder::new()
        .suffix(&format!(".{extension}"))
        .tempfile()?;
    copy.write_all(text.as_bytes())?;
    let copy = copy.into_temp_path();
    let output = Command::new(program)
        .args(args)
        .arg(&*copy)
        .output()
        .with_context(|| format!("cannot check the syntax: {program} did not start"))?;
    if output.status.success() {
        return Ok(());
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
}
