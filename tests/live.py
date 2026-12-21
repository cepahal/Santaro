"""Live stock Ollama regression tests. Run via python tests/live.py after cargo build --release."""
import argparse
import json
import os
from pathlib import Path
import random
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
FIXTURES = ROOT / "tests/live"
EXE = "santaro-router" + (".exe" if os.name == "nt" else "")


def fixture(task, work):
    if task in ("inventory", "ledger"):
        for name in (task + ".py", f"test_{task}.py"):
            shutil.copyfile(FIXTURES / (name + ".txt"), work / name)
        goal = (f"Fix all bugs in {task}.py to satisfy test_{task}.py. "
                f"Read test_{task}.py for exact behavior. Do not edit tests. "
                "Preserve the existing API. Run the test to confirm.")
        if task == "ledger":
            goal += (" Implement parse_csv(text) returning (date, account, cents) tuples "
                     "and Ledger with load(text), balance(account, as_of=None) and monthly_totals().")
        return goal, task + ".py", f"test_{task}.py", None
    if task == "slugify":
        return ("In textutil.py implement slugify(text): lowercase, replace each run of "
                "non-alphanumeric characters with a single hyphen, strip leading and trailing "
                "hyphens. Create test_textutil.py with at least four plain assert-based test "
                "functions and a main block that calls them all and then prints ok exactly once. Run the tests.",
                "textutil.py,test_textutil.py", "test_textutil.py", None)
    name = "transform_" + os.urandom(4).hex()
    k = random.randint(2, 71)
    bias = random.randint(1, 900)
    values = random.sample(range(-200, 200), 12)
    (work / "check.py").write_text(
        f"from {name} import transform\nassert transform({values}) == "
        f"{[x*k+bias for x in values if x%2]}\nprint('ok')\n")
    # Keep these cases in the test process, outside the worker's files and prompt.
    held_out = [[], [-999999999, 0, 2, 8], [-9, -9, 9], random.sample(range(-5000, 5001), 70)]
    check = f"from {name} import transform\n" + "\n".join(
        f"assert transform({xs}) == {[x*k+bias for x in xs if x%2]}" for xs in held_out)
    return (f"Create {name}.py with transform(values). Keep only odd integers, multiply "
            f"each by {k} and add {bias}. Return the transformed list in input order.",
            name + ".py", "check.py", check)


def run(binary, root, case, task):
    work = root / case
    work.mkdir()
    goal, files, test, hidden = fixture(task, work)
    original = (work / test).read_bytes() if (work / test).exists() else None
    prompt = root / (case + ".txt")
    prompt.write_text(goal)
    command = [binary, "delegate", "--dir", work, "--prompt-file", prompt,
               "--model", "ollama", "--files", files, "--verify", f"python {test}"]
    if task == "slugify":
        # Check output as well as exit status, so a partial solution gets feedback.
        (work / "verify.py").write_text(
            "import subprocess,sys\n"
            "output = subprocess.check_output([sys.executable,'test_textutil.py'])\n"
            "assert output.strip() == b'ok', 'Print ok exactly once after all tests, got ' + repr(output)\n"
            "print('ok')\n")
        command[-1] = "python verify.py"
        command.extend(["--reads", "verify.py"])
    elif original is not None:
        command.extend(["--reads", test])
    env = dict(os.environ, HOME=str(root), USERPROFILE=str(root), CODEX_HOME=str(root / ".codex"),
               AGENTLINK_HOME=str(root), BATON_AUTOSTART="0")
    for key in ("SANTARO_CONFIG", "LLM_ROUTER_CONFIG", "SANTARO_WORKER_TASK", "SANTARO_DEPTH",
                "SANTARO_RELAY_URL", "SANTARO_RELAY_TOKEN", "SANTARO_PARENT_BACKEND"):
        env.pop(key, None)
    env["PATH"] = os.pathsep.join(p for p in env["PATH"].split(os.pathsep)
                                  if not shutil.which("opencode", path=p))
    if task == "auto":
        # No model or category hint. Hide provider executables from this isolated
        # process to exercise stock classification + automatic local selection.
        idx = command.index("--model")
        del command[idx:idx+2]
        env.update(ProgramFiles=str(root), LOCALAPPDATA=str(root / "AppData/Local"),
                   npm_config_prefix=str(root / "npm"))
        env["PATH"] = os.pathsep.join(
            p for p in env["PATH"].split(os.pathsep)
            if p and not any(shutil.which(x, path=p) for x in ("codex", "agy", "claude")))
    start = time.monotonic()
    result = subprocess.run(command, env=env, capture_output=True, timeout=420)
    (root / (case + ".log")).write_bytes(result.stdout + result.stderr)
    print(case, round(time.monotonic()-start, 1), result.stdout.decode(errors="replace"), flush=True)
    if result.returncode or not result.stdout:
        raise RuntimeError(result.stderr.decode(errors="replace")[-600:])
    digest = json.loads(result.stdout)
    assert digest["status"] == "completed" and digest["latest"]["model"] == "ollama"
    assert not digest.get("earlier_attempts")
    if original is not None:
        assert (work / test).read_bytes() == original
    output = subprocess.check_output([sys.executable, test], cwd=work, timeout=20)
    assert output.strip() == b"ok"
    if hidden:
        subprocess.run([sys.executable, "-c", hidden], cwd=work, check=True, timeout=20)
    if task == "inventory":
        subprocess.run([sys.executable, "-c",
            "from inventory import Inventory\nx=Inventory()\n"
            "try: x.add(name='x',qty=0)\nexcept ValueError: pass\n"
            "else: raise AssertionError('lost validation')"], cwd=work, check=True, timeout=20)
    if task == "slugify":
        subprocess.run([sys.executable, "-c",
            "import ast, textutil as t; "
            "assert t.slugify('..A99 __xyZ!?') == 'a99-xyz' and t.slugify('!!') == ''; "
            "tree=ast.parse(open('test_textutil.py').read()); "
            "assert sum(isinstance(n, ast.FunctionDef) and any(isinstance(x,ast.Assert) "
            "for x in ast.walk(n)) for n in tree.body) >= 4"], cwd=work, check=True, timeout=20)



def cloud_test(binary, root, backend):
    """Requires authenticated CLI(s). Send only the synthetic exercise."""
    import sqlite3
    work = root / backend
    work.mkdir()
    relay = backend in ("relay", "relay-off")
    goal, files, test, hidden = fixture("inventory" if relay else "random", work)
    original = (work / test).read_bytes()
    prompt = root / (backend + ".txt")
    if relay:
        (work / "request.txt").write_text(goal)
        goal = ("Test the Santaro delegate command described below. Run it exactly once "
                "with --prompt-file request.txt --files inventory.py --reads test_inventory.py "
                "and the supplied directory. Do not edit files yourself. If delegate fails, "
                "quote the exact error text and report INCOMPLETE. Otherwise run python test_inventory.py "
                "and report the result.")
    else:
        goal += " Work directly. This is a single file. Do not delegate or run commands."
    prompt.write_text(goal)
    config = root / (backend + ".toml")
    state = root / (backend + "-state")
    template = (ROOT / "config.example.toml").read_text()
    template = template.replace("[routing]", f"[routing]\nworker_delegation = {str(relay).lower()}"
                                f"\ncodex_relay = {str(backend != 'relay-off').lower()}", 1)
    template = template.replace("timeout_seconds = 900", "timeout_seconds = 210")
    config.write_text(f"state_dir = {json.dumps(str(state))}\n" + template)
    env = dict(os.environ, SANTARO_CONFIG=str(config), BATON_AUTOSTART="0", AGENTLINK_HOME=str(root))
    selected = "codex" if relay else backend
    selection = [] if backend == "auto" else ["--model", selected, "--no-failover"]
    result = subprocess.run([binary, "delegate", "--dir", work, "--prompt-file", prompt,
                             *selection, "--files", files, "--reads", test,
                             "--verify", f"python {test}"], env=env, capture_output=True, timeout=300)
    (root / (backend + ".log")).write_bytes(result.stdout + result.stderr)
    assert (work / test).read_bytes() == original, "Worker changed a read-only test"
    print(backend, result.stdout.decode(errors="replace")[:1500], flush=True)
    if not result.stdout:
        raise RuntimeError(result.stderr.decode(errors="replace")[-600:])
    digest = json.loads(result.stdout)
    with sqlite3.connect(state / "state.db") as db:
        attempts = db.execute("select model,status from attempts order by id").fetchall()
        print("Attempts", attempts, flush=True)
        if backend == "relay-off":
            trace = db.execute("select stdout from attempts where model='codex'").fetchone()
            assert trace and "requires the santaro relay" in str(trace[0]).lower(), digest
    if backend == "relay-off":
        assert result.returncode and attempts[0][0] == "codex"
        assert (work / files).read_bytes() == (FIXTURES / (files + ".txt")).read_bytes()
        assert not any(m == "ollama" for m, _ in attempts)
        return
    assert result.returncode == 0 and digest["status"] == "completed"
    if backend != "auto":
        assert digest["latest"]["model"] == selected
        assert attempts == [(selected, "completed")] + ([("ollama", "completed")] if relay else [])
    assert subprocess.check_output([sys.executable, test], cwd=work, timeout=20).strip() == b"ok"
    if hidden:
        subprocess.run([sys.executable, "-c", hidden], cwd=work, check=True, timeout=20)

if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8",errors="replace")
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path, default=ROOT / "target/release" / EXE)
    parser.add_argument("--tasks", nargs="+", choices=["random", "inventory", "ledger", "slugify", "auto"], default=["auto", "inventory", "ledger", "slugify"])
    parser.add_argument("--repeat", type=int, default=2)
    parser.add_argument("--cloud", nargs="+", choices=["auto", "agy", "claude", "codex", "relay", "relay-off"])
    args = parser.parse_args()
    # Python's private Windows mkdtemp ACL excludes sandbox identities. Use
    # ordinary inherited project permissions for the sandbox integration test.
    if args.cloud:
        root = Path(tempfile.gettempdir()) / ("santaro-cloud-" + os.urandom(8).hex())
        root.mkdir()
    else:
        root = Path(tempfile.mkdtemp(prefix="santaro-live-"))
    print("Isolated home and results", root, flush=True)
    binary = args.binary.resolve(strict=True)
    failures = []
    for provider in args.cloud or []:
        try:
            cloud_test(binary, root, provider)
        except Exception as error:
            print(provider, "FAILED", repr(error), flush=True)
            failures.append(provider)
    for i in range(0 if args.cloud else args.repeat):
        for task in args.tasks:
            case = f"{task}-{i}"
            try:
                run(binary, root, case, task)
            except Exception as error:
                print(case, "FAILED", repr(error), flush=True)
                failures.append(case)
    if failures:
        sys.exit("Failed cases: " + ", ".join(failures))
    print("All live cases passed")
