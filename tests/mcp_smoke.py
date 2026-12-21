"""Exercise the actual launcher and public MCP protocol using a disposable home."""
import itertools
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
LAUNCHER = ROOT / "target/release" / ("santaro.exe" if os.name == "nt" else "santaro")


def exercise(server, home, config):
    ids = itertools.count(1)

    def call(method, params, notify=False):
        message = {"jsonrpc": "2.0", "method": method, "params": params}
        if not notify:
            message["id"] = next(ids)
        print(json.dumps(message), file=server.stdin, flush=True)
        if not notify:
            for line in server.stdout:
                reply = json.loads(line)
                if reply.get("id") == message["id"]:
                    assert "result" in reply, reply
                    return reply["result"]
            raise RuntimeError(f"MCP connection closed. See {home / 'launcher.log'}")

    def tool(name, **args):
        return call("tools/call", {"name": name, "arguments": args})

    call("initialize", {"protocolVersion": "2025-11-25", "capabilities": {},
                        "clientInfo": {"name": "smoke", "version": "1"}})
    call("notifications/initialized", {}, notify=True)
    data = tool("list_models")["structuredContent"]
    print(data["configured"], data["backends"], flush=True)
    assert Path(data["configured"]["config_file"]).samefile(config)
    assert all(data["configured"][k]["ok"] for k in ("classifier", "run_local"))
    work = home / "project"
    work.mkdir()
    name = "calc_" + os.urandom(4).hex()
    x = int.from_bytes(os.urandom(2))
    args = dict(goal=f"Create {name}.py with a Python function score(n) returning n squared minus {x}.",
                working_dir=str(work), files=[name + ".py"])
    # The server must reject an absent model even with cloud CLIs available.
    missing = "missing-" + os.urandom(8).hex()
    failure = tool("run_local", **args, model=missing)
    assert failure["isError"], failure
    failed = failure["structuredContent"]
    assert missing in failed["reason"] and failed["status"] == "failed", failed
    assert [a["model"] for a in failed["attempts"]] == ["ollama"]
    assert tool("get_task_status", task_id=failed["task_id"])["isError"]
    assert tool("wait_for_tasks", task_ids=[failed["task_id"]])["isError"]
    assert not (work / (name + ".py")).exists()
    # A new pinned task should still run after the failed one.
    task = tool("run_local", **args, async_mode=True,
                verify=f'python -c "from {name} import score; assert score(9) == {81-x}"')
    assert task["structuredContent"]["status"] == "accepted", task
    result = tool("wait_for_tasks", task_ids=[task["structuredContent"]["task_id"]],
                  timeout_seconds=240)
    finished = result["structuredContent"]["tasks"][0]
    assert not result["isError"] and finished["status"] == "completed", result
    assert finished["latest"]["model"] == "ollama", result
    subprocess.run([sys.executable, "-c", f"from {name} import score; assert score(-17)=={289-x}"],
                   cwd=work, check=True, timeout=15)
    print("MCP error propagation, pinned recovery and independent verification passed")


if __name__ == "__main__":
    home = Path(tempfile.mkdtemp(prefix="santaro-mcp-"))
    print("Isolated home and results", home, flush=True)
    config = home / ".config/santaro/config.toml"
    config.parent.mkdir(parents=True)
    shutil.copyfile(ROOT / "config.example.toml", config)
    env = {k: v for k, v in os.environ.items() if not k.startswith("SANTARO_")}
    env.update(USERPROFILE=str(home), HOME=str(home), CODEX_HOME=str(home / ".codex"),
               AGENTLINK_HOME=str(home), LLM_ROUTER_CONFIG=str(home / "bogus.toml"),
               BATON_AUTOSTART="0")
    with (home / "launcher.log").open("wb") as log:
        server = subprocess.Popen([LAUNCHER], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=log, env=env, text=True, encoding="utf8")
        try:
            exercise(server, home, config)
        finally:
            server.stdin.close()
            try:
                server.wait(timeout=15)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait()
                raise
