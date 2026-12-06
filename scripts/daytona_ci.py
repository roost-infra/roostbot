#!/usr/bin/env python3
"""Run a Rust CI command in an ephemeral Daytona sandbox (plan B).

Creates a sandbox from a snapshot that already has Rust 1.92, clones the repo
at the requested commit, runs the command, and deletes the sandbox. GitHub
Actions calls this so the job's conclusion is the CI status while the compute
runs on Daytona.

Usage:
  DAYTONA_TOKEN=... python3 scripts/daytona_ci.py \
    --repo roost-infra/roostbot --ref <sha|branch> \
    --command "cargo test --workspace"
"""
from __future__ import annotations

import json
import os
import shlex
import sys
import time
import urllib.request

TOKEN = os.environ["DAYTONA_TOKEN"]
APP = "https://app.daytona.io/api"
TOOLBOX = "https://proxy.app.daytona.io/toolbox"
SNAPSHOT = os.environ.get("DAYTONA_SNAPSHOT", "roostbot-rust-4c8g-v2")
REPO = os.environ.get("REPO", "roost-infra/roostbot")


def api(method: str, path: str, body: dict | None = None, timeout: int = 120) -> dict:
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(f"{APP}{path}", data=data, method=method,
                                 headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        raw = r.read()
    return json.loads(raw) if raw else {}


def exec_cmd(sid: str, cmd: str, timeout: int = 3600, retries: int = 4) -> tuple[int, str]:
    """Run one toolbox command.

    响应丢失时重发的是**整个请求**，toolbox 无法区分重试和新调用，所以只有
    可以安全执行两次的命令才配 retries>1：读取、幂等写文件，以及下面由
    `/root/ci.lock` 守护的 CI 启动（重发只会恢复已有任务，不会重跑 CI）。
    """
    req = urllib.request.Request(
        f"{TOOLBOX}/{sid}/process/execute",
        data=json.dumps({"command": cmd, "timeout": timeout}).encode(),
        headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"},
    )
    last = None
    for attempt in range(retries):
        try:
            with urllib.request.urlopen(req, timeout=timeout + 120) as r:
                out = json.load(r)
            return int(out.get("exitCode", 1)), out.get("result", "")
        except Exception as e:  # transient toolbox/proxy errors
            last = e
            print(f"exec retry: {e} state={api('GET', f'/sandbox/{sid}').get('state','?')}", file=sys.stderr)
            if attempt + 1 < retries:
                time.sleep(5)
    raise SystemExit(f"exec failed after {retries} attempts: {last}")


def main() -> int:
    args = sys.argv[1:]
    repo = REPO
    ref, command = "main", "cargo test --workspace"
    for i, a in enumerate(args):
        if a == "--ref":
            ref = args[i + 1]
        elif a == "--command":
            command = args[i + 1]
        elif a == "--repo":
            repo = args[i + 1]
    name = f"ci-{int(time.time())}"
    print(f"creating sandbox {name} from {SNAPSHOT}", file=sys.stderr)
    box = api("POST", "/sandbox", {"name": name, "snapshot": SNAPSHOT, "autoStopInterval": 60,
                                   "labels": {"purpose": "github-ci"}})
    sid = box["id"]
    print(f"sandbox {sid} state={box.get('state')} err={box.get('errorReason')}", file=sys.stderr)
    try:
        for _ in range(120):
            if api("GET", f"/sandbox/{sid}").get("state") == "started":
                break
            time.sleep(5)
        else:
            raise SystemExit("sandbox did not start")
        time.sleep(15)
        script = f"""#!/bin/sh
set -eu
export PATH=/root/.cargo/bin:$PATH
cd /opt
rm -rf repo
git clone --filter=blob:none https://github.com/{repo}.git repo
cd repo
git fetch -q origin {shlex.quote(str(ref))}
git reset -q --hard FETCH_HEAD
{command}
"""
        import base64
        b64 = base64.b64encode(script.encode()).decode()
        exec_cmd(sid, f"echo {b64} | base64 -d > /root/ci.sh; chmod +x /root/ci.sh; rm -f /root/ci.exit /root/ci.lock")
        # 启动请求必须立刻返回：`ci.sh` 和退出码写入要在**同一个**后台组里，
        # 否则 `nohup ci.sh` 在前台跑，启动请求会一直等到 CI 结束（30s 就被砍）。
        # `/root/ci.lock` 由后台 worker 自己抢：响应丢失后重发时，先到的 worker
        # 已占锁，后到的直接退出——恢复已有任务而不是重跑 CI；启动请求本身也
        # 不会在“已占锁、还没起 worker”的窗口里中断而留下无人执行的任务。
        exec_cmd(
            sid,
            # 日志重定向必须在**拿到锁之后**：否则重发启动请求时的第二个 worker
            # 会在 mkdir 失败退出之前就把已有的 ci.log 清空，前一个 worker 的错误
            # 信息就没了（CI 不会重跑，但现场丢了）。
            "nohup sh -c 'mkdir /root/ci.lock 2>/dev/null && "
            "{ /root/ci.sh; echo $? > /root/ci.exit; } > /root/ci.log 2>&1' "
            "> /dev/null 2>&1 & echo started",
            30,
        )
        rc = None
        for _ in range(240):
            time.sleep(10)
            _, out = exec_cmd(sid, "cat /root/ci.exit 2>/dev/null || true", 30)
            if out.strip():
                rc = int(out.strip())
                break
        _, log = exec_cmd(sid, "tail -100 /root/ci.log 2>/dev/null", 60)
        print(log)
        print(f"exit={rc}", file=sys.stderr)
        return 0 if rc == 0 else 1
    finally:
        api("DELETE", f"/sandbox/{sid}")


if __name__ == "__main__":
    raise SystemExit(main())
