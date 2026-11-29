#!/usr/bin/env node
// One remote coding job. Reads the job file written by server.mjs, runs Claude
// Code in a Daytona sandbox, pushes a branch and opens a PR. All progress goes
// to STATE/logs/<job>.log; stdout is unused (spawned detached).
import { readFileSync, writeFileSync, appendFileSync, mkdirSync } from 'node:fs'
import { homedir } from 'node:os'
import { dirname, join } from 'node:path'

const jobFile = process.argv[2]
if (!jobFile) process.exit(2)
const STATE = process.env.REMOTE_CODER_STATE ?? join(homedir(), '.roostbot', 'remote-coder')
mkdirSync(join(STATE, 'logs'), { recursive: true })
const job = JSON.parse(readFileSync(jobFile, 'utf8'))
const LOG = join(STATE, 'logs', `${job.id}.log`)
const APP = 'https://app.daytona.io/api'
const BOX = 'https://proxy.app.daytona.io/toolbox'
const TOKEN = process.env.DAYTONA_TOKEN
const KEY = process.env.DEEPSEEK_API_KEY
const GH = process.env.GH_TOKEN
const SNAPSHOT = process.env.REMOTE_CODER_SNAPSHOT ?? 'roostbot-coder-4c8g-v3'
const BRANCH = `agent/remote-${job.issue}-${Date.now().toString(36)}`

const log = (m) => appendFileSync(LOG, `${new Date().toISOString()} ${m}\n`)
const save = () => writeFileSync(jobFile, JSON.stringify(job, null, 2))

async function api(method, path, body) {
  const res = await fetch(`${APP}${path}`, {
    method, headers: { Authorization: `Bearer ${TOKEN}`, 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  if (!res.ok) throw new Error(`api ${method} ${path}: ${res.status} ${await res.text()}`)
  const text = await res.text()
  return text ? JSON.parse(text) : {}
}

async function exec(cmd, timeout = 900) {
  for (let i = 0; i < 4; i++) {
    try {
      const res = await fetch(`${BOX}/${job.sandboxId}/process/execute`, {
        method: 'POST', headers: { Authorization: `Bearer ${TOKEN}`, 'Content-Type': 'application/json' },
        body: JSON.stringify({ command: cmd, timeout }),
      })
      if (!res.ok) throw new Error(`toolbox ${res.status}: ${(await res.text()).slice(0, 300)}`)
      const out = await res.json()
      return { code: Number(out.exitCode ?? 1), text: String(out.result ?? '') }
    } catch (e) {
      log(`exec retry ${i}: ${e.message}`)
      await new Promise((r) => setTimeout(r, 5000))
    }
  }
  throw new Error('toolbox unreachable')
}

async function github(method, path, body) {
  const res = await fetch(`https://api.github.com${path}`, {
    method, headers: { Authorization: `Bearer ${GH}`, Accept: 'application/vnd.github+json', 'Content-Type': 'application/json' },
    body: body === undefined ? undefined : JSON.stringify(body),
  })
  const text = await res.text()
  if (!res.ok) throw new Error(`github ${method} ${path}: ${res.status} ${text.slice(0, 300)}`)
  return text ? JSON.parse(text) : {}
}

async function main() {
  job.status = 'running'; job.branch = BRANCH; save()
  const issue = await github('GET', `/repos/${job.repo}/issues/${job.issue}`)
  log(`issue #${job.issue}: ${issue.title}`)

  const box = await api('POST', '/sandbox', { name: job.id, snapshot: SNAPSHOT, autoStopInterval: 90, labels: { purpose: 'remote-coder' } })
  job.sandboxId = box.id; save()
  log(`sandbox ${box.id} created`)
  for (let i = 0; i < 120; i++) {
    if ((await api('GET', `/sandbox/${box.id}`)).state === 'started') break
    await new Promise((r) => setTimeout(r, 5000))
  }
  await new Promise((r) => setTimeout(r, 15000))

  // Non-root user + system-wide Rust so Claude Code accepts skip-permissions.
  const cloneUrl = `https://x-access-token:${GH}@github.com/${job.repo}.git`
  const prep = `set -e
id coder >/dev/null 2>&1 || useradd -m -s /bin/bash coder
mkdir -p /opt/work && chown coder:coder /opt/work
rm -rf /opt/work/repo
su coder -c 'set -e
cd /opt/work
git clone --depth 1 --branch ${job.base} ${cloneUrl} repo
cd repo
git config user.name "remote-coder"
git config user.email "remote-coder@localhost"
git checkout -b ${BRANCH}
'
chown -R coder:coder /opt/work
`
  const p = await exec(prep, 600)
  log(`prep exit=${p.code}\n${p.text.slice(-800)}`)
  if (p.code !== 0) throw new Error('prepare failed')

  const body = String(issue.body ?? '').slice(0, 20000)
  const prompt = `你要在仓库里实现 GitHub issue #${job.issue}：${issue.title}

${body}

${job.instructions ? `额外要求：\n${job.instructions}\n` : ''}
规则：
- 先读 AGENTS.md，遵守仓库规则；不要引入新依赖，不改无关文件。
- 改完运行 cargo fmt，并对受影响 crate 运行 cargo check -p <crate>（能更小就只 check 相关 crate）。
- 代码写完后 git add -A && git commit，commit message 用 conventional 格式并引用 #${job.issue}。
- 不要 push、不要开 PR、不要 merge；工作目录 /opt/work/repo。
- 不要反复探索：读完必要文件就开始改，优先最小实现；不要运行全量 workspace 构建。
- 最后用中文给出 3-5 行摘要：改了哪些文件、验证了什么、遗留风险。
`
  const b64 = Buffer.from(prompt).toString('base64')
  const run = `echo ${b64} | base64 -d > /opt/work/prompt.md
chown coder:coder /opt/work/prompt.md
cat > /opt/work/run.sh <<'EOS'
#!/bin/sh
export HOME=/home/coder
export PATH=/usr/local/cargo/bin:$PATH
export CARGO_BUILD_JOBS=4
export ANTHROPIC_BASE_URL=https://api.deepseek.com/anthropic
export ANTHROPIC_AUTH_TOKEN=${KEY}
export ANTHROPIC_MODEL=deepseek-chat
cd /opt/work/repo
cat /opt/work/prompt.md | timeout 2400 claude -p --output-format text --max-turns 120 --allowedTools Read,Write,Edit,Bash,Grep,Glob --dangerously-skip-permissions
EOS
chmod +x /opt/work/run.sh; chown coder:coder /opt/work/run.sh
rm -f /opt/work/exit
nohup su coder -c 'sh /opt/work/run.sh > /opt/work/out.log 2>&1; echo $? > /opt/work/exit' >/dev/null 2>&1 &
echo started`
  await exec(run, 60)
  let rc = null
  for (let i = 0; i < 280; i++) {
    await new Promise((r) => setTimeout(r, 10000))
    const e = await exec('cat /opt/work/exit 2>/dev/null || true', 30)
    if (e.text.trim()) { rc = Number(e.text.trim()); break }
  }
  const out = await exec('tail -80 /opt/work/out.log 2>/dev/null || true', 60)
  log(`claude exit=${rc}\n${out.text.slice(-3000)}`)

  // Commit anything Claude left uncommitted, then push the branch.
  const finish = `set -e
su coder -c 'set -e
cd /opt/work/repo
git add -A
git diff --cached --quiet || git commit -m "feat: implement #${job.issue} (remote coder)"
git push origin HEAD:${BRANCH}
git rev-parse HEAD
'`
  const f = await exec(finish, 300)
  log(`push exit=${f.code}\n${f.text.slice(-800)}`)
  if (f.code !== 0) throw new Error('push failed')
  const sha = f.text.trim().split('\n').pop()

  const pr = await github('POST', `/repos/${job.repo}/pulls`, {
    title: `feat: ${issue.title} (#${job.issue})`,
    head: BRANCH, base: job.base,
    body: `由 remote-coder 在 Daytona 沙箱中实现（Claude Code + DeepSeek）。\n\nCloses #${job.issue}\n\n---\n${out.text.slice(-4000)}`,
  })
  job.prUrl = pr.html_url; job.sha = sha; job.status = 'done'; job.finishedAt = new Date().toISOString(); save()
  log(`PR ${pr.html_url}`)
  // Wake the superagent ticket that dispatched this job: a comment on the
  // issue reaches its subscribed Executor.
  await github('POST', `/repos/${job.repo}/issues/${job.issue}/comments`, {
    body: `@JingXuanCoder remote-coder 已完成：#${job.issue} → ${pr.html_url}\n\n分支 \`${BRANCH}\`，请按正常 PR 流程看 CI/review。`,
  }).catch((e) => log(`issue comment failed: ${e.message}`))
}

main().catch(async (err) => {
  job.status = 'failed'; job.error = String(err.message ?? err); save(); log(`FAILED ${job.error}`)
}).finally(async () => {
  if (job.sandboxId && process.env.REMOTE_CODER_KEEP_SANDBOX !== '1') {
    await api('DELETE', `/sandbox/${job.sandboxId}`).catch(() => {})
    log('sandbox deleted')
  }
})
