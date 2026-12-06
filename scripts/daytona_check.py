#!/usr/bin/env python3
"""Run cargo fmt/check/clippy in the persistent Daytona devbox.

The sandbox keeps `/opt/target` (CARGO_TARGET_DIR) across stop/start, so an
incremental check reuses dependencies and is much faster than a cold CI run.
This is a pre-CI filter, not a replacement for GitHub CI.

Usage:
  DAYTONA_TOKEN=... DAYTONA_SANDBOX_ID=... \
  python3 scripts/daytona_check.py [--ref main | --pr 182] [--cmd "cargo check -p roostbot-agent"]

`--ref` 是**远端 ref 名**（`main`、`release`、`refs/pull/182/head`），原样交给
`git fetch origin`。本地远端跟踪引用（`origin/main`）不是远端 ref 名，不要传：
远端可以同时有 `origin/release` 和 `release` 两条分支，任何前缀改写都会指错。
"""
from __future__ import annotations

import json
import os
import shlex
import sys
import time
import urllib.request

TOKEN = os.environ["DAYTONA_TOKEN"]
SANDBOX = os.environ["DAYTONA_SANDBOX_ID"]
REPO_DIR = os.environ.get("REPO_DIR", "/opt/roostbot")
TARGET = os.environ.get("CARGO_TARGET_DIR", "/opt/target")


def api(method: str, path: str, body: dict | None = None, timeout: int = 60) -> dict:
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(
        f"https://app.daytona.io/api{path}", data=data, method=method,
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=timeout) as r:
        raw = r.read()
    return json.loads(raw) if raw else {}


def exec_cmd(cmd: str, timeout: int = 900) -> str:
    body = {"command": cmd, "timeout": timeout}
    req = urllib.request.Request(
        f"https://proxy.app.daytona.io/toolbox/{SANDBOX}/process/execute",
        data=json.dumps(body).encode(),
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=timeout + 60) as r:
        return json.load(r).get("result", "")


def state() -> str:
    return api("GET", f"/sandbox/{SANDBOX}").get("state", "")


def ensure_started() -> None:
    if state() != "started":
        print(f"starting sandbox ({state()})...", file=sys.stderr)
        api("POST", f"/sandbox/{SANDBOX}/start", {})
        for _ in range(60):
            time.sleep(5)
            if state() == "started":
                return
        raise SystemExit("sandbox did not start")


def main() -> int:
    args = sys.argv[1:]
    ref, cmd = "main", "cargo check -p roostbot-agent"
    for i, a in enumerate(args):
        if a == "--ref":
            ref = args[i + 1]
        elif a == "--pr":
            ref = f"refs/pull/{args[i + 1]}/head"
        elif a == "--cmd":
            cmd = args[i + 1]
    # 启动也放进 try：`ensure_started()` 成功后，后续轮询若抛异常，
    # 机器已经开着，必须走 finally 的停止路径，不能把机器丢在那儿。
    try:
        ensure_started()
        script = f"""#!/bin/sh
set -e
export HOME=/home/ubuntu
export PATH=/home/ubuntu/.cargo/bin:$PATH
export CARGO_TARGET_DIR={shlex.quote(TARGET)}
export CARGO_BUILD_JOBS=4
cd {shlex.quote(REPO_DIR)}
git fetch -q origin "{ref}"
git reset -q --hard FETCH_HEAD
cargo fmt --check
{cmd}
echo CHECK_OK
"""
        import base64
        b64 = base64.b64encode(script.encode()).decode()
        exec_cmd(f"echo {b64} | base64 -d > /home/ubuntu/check.sh; chmod 644 /home/ubuntu/check.sh; rm -f /home/ubuntu/check.exit")
        exec_cmd("nohup su - ubuntu -c 'bash /home/ubuntu/check.sh > /home/ubuntu/check.log 2>&1; echo $? > /home/ubuntu/check.exit' >/dev/null 2>&1 & echo started")
        rc = ""
        for _ in range(180):
            time.sleep(5)
            rc = exec_cmd("cat /home/ubuntu/check.exit 2>/dev/null || true", 60).strip()
            if rc:
                break
        log = exec_cmd("tail -80 /home/ubuntu/check.log 2>/dev/null", 60)
        print(log)
        print(f"exit={rc}", file=sys.stderr)
        return 0 if rc == "0" else 1
    finally:
        api("POST", f"/sandbox/{SANDBOX}/stop", {})
        print("sandbox stopped", file=sys.stderr)


if __name__ == "__main__":
    raise SystemExit(main())
