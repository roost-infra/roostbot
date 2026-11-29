#!/usr/bin/env node
// CLI wrapper around the remote-coder MCP server, for shells/workers that only
// have Bash. Reads secrets from $REMOTE_CODER_ENV (default
// ~/.roostbot/remote-coder/env) so they never appear in repo files.
import { spawn } from 'node:child_process'
import { existsSync, readFileSync } from 'node:fs'
import { homedir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const envFile = process.env.REMOTE_CODER_ENV ?? join(homedir(), '.roostbot', 'remote-coder', 'env')
const env = { ...process.env }
if (existsSync(envFile)) {
  for (const line of readFileSync(envFile, 'utf8').split('\n')) {
    const m = /^([A-Z0-9_]+)=(.*)$/.exec(line.trim())
    if (m) env[m[1]] = m[2]
  }
}

const [cmd, ...rest] = process.argv.slice(2)
const arg = (name, fallback) => {
  const i = rest.indexOf(name)
  return i >= 0 && rest[i + 1] ? rest[i + 1] : fallback
}
if (!cmd || ['-h', '--help'].includes(cmd)) {
  console.log(`usage:
  remote-coder start --issue <n> [--instructions <text>] [--repo o/n] [--base main]
  remote-coder status --job <id>
  remote-coder list [--limit 10]
  remote-coder stop --job <id>`)
  process.exit(cmd ? 0 : 1)
}

const call = new Promise((resolve, reject) => {
  const child = spawn(process.execPath, [join(HERE, 'server.mjs')], { env, stdio: ['pipe', 'pipe', 'inherit'] })
  let buf = ''
  const done = (text) => { child.kill(); resolve(text) }
  child.stdout.on('data', (d) => {
    buf += d
    for (const line of buf.split('\n')) {
      if (!line.trim()) continue
      try {
        const msg = JSON.parse(line)
        if (msg.id === 2) {
          if (msg.error) reject(new Error(msg.error.message))
          else done(msg.result?.content?.[0]?.text ?? '')
        }
      } catch {}
    }
  })
  child.on('error', reject)
  const send = (o) => child.stdin.write(`${JSON.stringify(o)}\n`)
  send({ jsonrpc: '2.0', id: 1, method: 'initialize' })
  const a = { issue: Number(arg('--issue', '0')), instructions: arg('--instructions', ''), repo: arg('--repo', undefined), base: arg('--base', undefined) }
  if (cmd === 'start') send({ jsonrpc: '2.0', id: 2, method: 'tools/call', params: { name: 'remote_coder_start', arguments: a } })
  else if (cmd === 'status') send({ jsonrpc: '2.0', id: 2, method: 'tools/call', params: { name: 'remote_coder_status', arguments: { job_id: arg('--job', '') } } })
  else if (cmd === 'list') send({ jsonrpc: '2.0', id: 2, method: 'tools/call', params: { name: 'remote_coder_list', arguments: { limit: Number(arg('--limit', '10')) } } })
  else if (cmd === 'stop') send({ jsonrpc: '2.0', id: 2, method: 'tools/call', params: { name: 'remote_coder_stop', arguments: { job_id: arg('--job', '') } } })
  else { child.kill(); reject(new Error(`unknown command: ${cmd}`)) }
})
call.then((t) => console.log(t)).catch((e) => { console.error(String(e.message ?? e)); process.exit(1) })
