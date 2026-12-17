#!/usr/bin/env python3
"""Exercise the real Android RPC client against a throwaway `clite-rust serve` (mock provider).

Needs only Python's standard library, plus Java and the Android SDK for Gradle. The server
binary comes from CLITE_RUST_BIN, else target/release or target/debug of this repository,
else `clite-rust` on PATH. No real provider credentials or existing state are used: the
server runs in a temporary CLITE_RUST_HOME.
"""

from __future__ import annotations

import os
import re
import secrets
import shutil
import selectors
import subprocess
import tempfile
import time
from pathlib import Path


def server_binary(repo: Path) -> str:
    explicit = os.environ.get("CLITE_RUST_BIN", "").strip()
    if explicit:
        return explicit
    for profile in ("release", "debug"):
        candidate = repo / "target" / profile / "clite-rust"
        if candidate.is_file():
            return str(candidate)
    found = shutil.which("clite-rust")
    if found:
        return found
    raise RuntimeError("no clite-rust binary: build it with `cargo build --release -p clite-cli`")


def main() -> int:
    android = Path(__file__).resolve().parents[1]
    binary = server_binary(android.parents[1])
    with tempfile.TemporaryDirectory(prefix="clite-android-smoke-") as temp:
        home = Path(temp)
        (home / "config.yaml").write_text("model:\n  provider: mock\n  default: mock-1\n")
        token = secrets.token_urlsafe(32)
        env = dict(os.environ, CLITE_RUST_HOME=temp, CLITE_SESSION_TOKEN=token)
        with (home / "backend.log").open("w") as log:
            backend = subprocess.Popen(
                [binary, "serve", "--host", "127.0.0.1", "--port", "0"],
                cwd=temp,
                env=env,
                stdout=subprocess.PIPE,
                stderr=log,
                text=True,
            )
            try:
                selector = selectors.DefaultSelector()
                selector.register(backend.stdout, selectors.EVENT_READ)
                deadline = time.monotonic() + 30
                port = None
                while time.monotonic() < deadline:
                    if backend.poll() is not None:
                        raise RuntimeError("Mock backend exited before readiness")
                    if not selector.select(timeout=0.5):
                        continue
                    match = re.fullmatch(r"CLITE_BACKEND_READY port=(\d+)\s*", backend.stdout.readline())
                    if match:
                        port = match.group(1)
                        break
                selector.close()
                if port is None:
                    raise RuntimeError("Mock backend did not become ready within 30 seconds")
                test_env = dict(
                    os.environ,
                    CLITE_ANDROID_TEST_SERVER=f"http://127.0.0.1:{port}",
                    CLITE_ANDROID_TEST_TOKEN=token,
                )
                # A new daemon observes this run's ephemeral environment; never print it.
                return subprocess.run(  # noqa: S603 - runs the repository's checked-in Gradle wrapper
                    [
                        str(android / "gradlew"),
                        "--no-daemon",
                        "--console=plain",
                        ":app:testDebugUnitTest",
                        "--tests",
                        "ai.clite.android.BackendIntegrationTest",
                        "--rerun-tasks",
                    ],
                    cwd=android,
                    env=test_env,
                    check=False,
                ).returncode
            finally:
                backend.terminate()
                try:
                    backend.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    backend.kill()
                    backend.wait()


if __name__ == "__main__":
    raise SystemExit(main())
