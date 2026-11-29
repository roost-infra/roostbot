#!/usr/bin/env python3
"""Claude Code (DeepSeek-backed) PR reviewer running inside a Daytona sandbox.

Why chunks: Claude Code's agent loop with DeepSeek does not terminate reliably
on a whole-PR diff (it keeps calling tools / exceeds the model window), so we
run the review with tools disabled, one diff chunk at a time, and merge the
findings.

Usage:
  DAYTONA_TOKEN=... DAYTONA_SANDBOX_ID=... DEEPSEEK_API_KEY=... \
  GH_BIN=gh python3 scripts/claude_review.py 182 [--post]
"""
from __future__ import annotations

import base64
import json
import os
import shlex
import subprocess
import sys
import time
import urllib.request

REPO = os.environ.get("REPO", "roost-infra/roostbot")
REPO_DIR = os.environ.get("REPO_DIR", "/opt/roostbot")
GH = os.environ.get("GH_BIN", "gh")
API = "https://proxy.app.daytona.io/toolbox"
TOKEN = os.environ["DAYTONA_TOKEN"]
SANDBOX = os.environ["DAYTONA_SANDBOX_ID"]
KEY = os.environ["DEEPSEEK_API_KEY"]
BASE = os.environ.get("ANTHROPIC_BASE_URL", "https://api.deepseek.com/anthropic")
MODEL = os.environ.get("ANTHROPIC_MODEL", "deepseek-chat")
CHUNK_LINES = int(os.environ.get("REVIEW_CHUNK_LINES", "260"))

PROMPT = """你是一个严格的代码评审者。下面是一个 PR 的 diff 片段。
只报真实缺陷：数据完整性、并发/竞态、契约破坏、安全、错误处理、资源泄漏。
不报风格/命名/格式（CI clippy 已覆盖）。最多 5 条，按严重度排序；没有就写 LGTM。
格式：`severity | 文件:行 | 问题 | 修法`。用中文 Markdown，不要使用工具。"""


def gh(*args: str) -> str:
    return subprocess.run([GH, *args], check=True, capture_output=True, text=True).stdout


def exec_cmd(cmd: str, timeout: int = 300) -> str:
    body = json.dumps({"command": cmd, "timeout": timeout}).encode()
    req = urllib.request.Request(f"{API}/{SANDBOX}/process/execute", data=body,
                                 headers={"Authorization": f"Bearer {TOKEN}", "Content-Type": "application/json"})
    with urllib.request.urlopen(req, timeout=timeout + 30) as r:
        out = json.load(r)
    return out.get("result", "")


def sandbox_state() -> str:
    req = urllib.request.Request(f"https://app.daytona.io/api/sandbox/{SANDBOX}",
                                 headers={"Authorization": f"Bearer {TOKEN}"})
    with urllib.request.urlopen(req, timeout=30) as r:
        return json.load(r).get("state", "")


def sandbox_action(action: str) -> None:
    req = urllib.request.Request(f"https://app.daytona.io/api/sandbox/{SANDBOX}/{action}",
                                 data=b"", method="POST",
                                 headers={"Authorization": f"Bearer {TOKEN}"})
    try:
        urllib.request.urlopen(req, timeout=60).read()
    except Exception as e:
        if action != "start":
            raise
        # Startup is confirmed by polling, even if the request fails.
        print(f"sandbox {action} failed: {e}", file=sys.stderr)


def ensure_started() -> None:
    state = sandbox_state()
    if state != "started":
        print(f"starting sandbox ({state})...", file=sys.stderr)
        sandbox_action("start")
        for _ in range(60):
            time.sleep(5)
            if sandbox_state() == "started":
                return
        raise SystemExit("sandbox did not start")


def chunks(diff: str) -> list[str]:
    parts, cur, n = [], [], 0
    for line in diff.splitlines(keepends=True):
        if line.startswith("diff --git ") and n > 0 and n + 1 > CHUNK_LINES:
            parts.append("".join(cur)); cur, n = [], 0
        cur.append(line); n += 1
    if cur:
        parts.append("".join(cur))
    return parts


def review(pr: str) -> str:
    diff = gh("pr", "diff", pr, "--repo", REPO)
    pieces = chunks(diff)
    print(f"PR #{pr}: {len(diff.splitlines())} diff lines, {len(pieces)} chunk(s)", file=sys.stderr)
    repo_dir = REPO_DIR
    if repo_dir and not repo_dir.startswith("/"):
        repo_dir = f"./{repo_dir}"
    findings = []
    for i, piece in enumerate(pieces, 1):
        prompt = PROMPT + f"\n\n===== chunk {i}/{len(pieces)} =====\n" + piece
        b64 = base64.b64encode(prompt.encode()).decode()
        exec_cmd(f"echo {b64} | base64 -d > /home/ubuntu/chunk.md; chown ubuntu:ubuntu /home/ubuntu/chunk.md")
        inner = f"""#!/bin/sh
export ANTHROPIC_BASE_URL="{BASE}"
export ANTHROPIC_AUTH_TOKEN="{KEY}"
export ANTHROPIC_MODEL="{MODEL}"
export HOME=/home/ubuntu
if ! cd -- {shlex.quote(repo_dir)}; then
  echo repo-cd-failed > /home/ubuntu/chunk.exit
  exit 1
fi
cat /home/ubuntu/chunk.md | timeout 240 claude -p --output-format text --max-turns 2 \
  --disallowedTools Bash,Read,Grep,Glob,Edit,Write --dangerously-skip-permissions \
  > /home/ubuntu/chunk-out.md 2>/home/ubuntu/chunk.err
echo $? > /home/ubuntu/chunk.exit
"""
        ib64 = base64.b64encode(inner.encode()).decode()
        # mktemp creates a private file owned by ubuntu before any credentials are written.
        write_inner = f"""umask 077
tmp=$(mktemp /home/ubuntu/.inner.XXXXXX) || exit 1
trap 'rm -f -- "$tmp"' EXIT
echo {ib64} | base64 -d > "$tmp" &&
  mv -fT -- "$tmp" /home/ubuntu/inner.sh &&
  rm -f /home/ubuntu/chunk.exit &&
  echo inner-ready"""
        if exec_cmd(f"su - ubuntu -c {shlex.quote(write_inner)}").strip() != "inner-ready":
            raise SystemExit("Claude review aborted: could not prepare /home/ubuntu/inner.sh")
        exec_cmd("nohup su - ubuntu -c 'bash /home/ubuntu/inner.sh' >/dev/null 2>&1 & echo started")
        for _ in range(60):
            time.sleep(5)
            status = exec_cmd("cat /home/ubuntu/chunk.exit 2>/dev/null || true").strip()
            if status == "repo-cd-failed":
                raise SystemExit(f"Claude review aborted: ubuntu could not enter REPO_DIR {REPO_DIR!r}")
            if status:
                break
        raw = exec_cmd("base64 -w0 /home/ubuntu/chunk-out.md 2>/dev/null || true").strip()
        try:
            text = base64.b64decode(raw).decode(errors="replace")
        except Exception:
            text = raw
        text = "\n".join(l for l in text.splitlines() if "doesn't recognize the model" not in l and "unrecognized_model" not in l)
        if text.strip() and "LGTM" not in text:
            findings.append(f"### chunk {i}\n\n{text.strip()}")
    return "\n\n".join(findings) if findings else "LGTM — Claude review found no real defects."


def main() -> int:
    pr = sys.argv[1]
    keep = "--keep" in sys.argv
    try:
        ensure_started()
        out = review(pr)
        print(out)
        if "--post" in sys.argv:
            body = f"## 🤖 Claude review (DeepSeek / Claude Code in Daytona)\n\n{out}\n\n*自动生成，供参考；以 CI 与人工判断为准。*"
            subprocess.run([GH, "pr", "comment", pr, "--repo", REPO, "--body", body], check=True)
    finally:
        if not keep:
            sandbox_action("stop")
            print("sandbox stopped (use --keep to leave it running)", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
