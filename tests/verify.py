"""Run the isolated Rust suite, database check and optional live tests."""
import argparse
import hashlib
from pathlib import Path
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[1]
STATE = Path.home() / ".local/share/santaro/state.db"


def digest():
    if STATE.is_file():
        with STATE.open("rb") as db:
            return hashlib.file_digest(db, "sha256").hexdigest()
    return None


def run(*args):
    subprocess.run(args, cwd=ROOT, check=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--offline-only", action="store_true", help="Skip live model tests")
    parser.add_argument("--cloud", action="store_true", help="Also use real provider accounts")
    opts = parser.parse_args()
    if opts.cloud and opts.offline_only:
        parser.error("Choose one of --cloud and --offline-only")
    run("cargo", "build", "--locked", "--release")
    before = digest()
    try:
        run("cargo", "test", "--release", "--locked", "--", "--test-threads=3")
    finally:
        after = digest()
        print("Santaro database before and after", before, after, flush=True)
        if before != after:
            sys.exit("The real database changed. Check concurrent activity and test isolation.")
    if not opts.offline_only:
        run(sys.executable, "tests/live.py")
        run(sys.executable, "tests/mcp_smoke.py")
    if opts.cloud:
        run(sys.executable, "tests/live.py", "--cloud", "auto", "codex", "relay-off", "relay", "claude", "agy")
