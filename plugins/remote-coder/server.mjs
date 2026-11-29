#!/usr/bin/env node
// Remote Coder MCP server: dispatch coding jobs to a Daytona sandbox running
// Claude Code (DeepSeek-backed), then open a PR. Diagnostics go to stderr;
// stdout is JSON-RPC only.
import { spawn } from 'node:child_process'
import { createInterface } from 'node:readline'
import { existsSync, mkdirSync, readFileSync, readdirSync, writeFileSync } from 'node:fs'
import { homedir } from 'node:os'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const HERE = dirname(fileURLToPath(import.meta.url))
const STATE = process.env.REMOTE_CODER_STATE ?? join(homedir(), '.roostbot', 'remote-coder')
const JOBS = join(STATE, 'jobs')
const LOGS = join(STATE, 'logs')
const MAX_RUNNING = Number(process.env.REMOTE_CODER_MAX_RUNNING ?? '3')
mkdirSync(JOBS, { recursive: true })
mkdirSync(LOGS, { recursive: true })

const tools = [
  {
    name: 'remote_coder_start',
    description: 'Start a remote coding job: a Daytona sandbox clones the repo, Claude Code (DeepSeek) implements the GitHub issue, commits, pushes a branch, and a PR is opened. Returns a job id; poll remote_coder_status.',
    inputSchema: {
      type: 'object',
      properties: {
        issue: { type: 'number', description: 'GitHub issue number in REPO' },
        repo: { type: 'string', description: 'owner/name (default: REMOTE_CODER_REPO)' },
        base: { type: 'string', description: 'base branch (default main)' },
        instructions: { type: 'string', description: 'extra implementation instructions' },
      },
      required: ['issue'],
    },
  },
  {
    name: 'remote_coder_status',
    description: 'Read a remote coding job: state, sandbox id, branch, PR url, log tail.',
    inputSchema: { type: 'object', properties: { job_id: { type: 'string' } }, required: ['job_id'] },
  },
  {
    name: 'remote_coder_list',
    description: 'List recent remote coding jobs.',
    inputSchema: { type: 'object', properties: { limit: { type: 'number' } } },
  },
  {
    name: 'remote_coder_stop',
    description: 'Stop a running job and delete its sandbox.',
    inputSchema: { type: 'object', properties: { job_id: { type: 'string' } }, required: ['job_id'] },
  },
]

function send(msg) { process.stdout.write(`${JSON.stringify(msg)}\n`) }

function readJob(id) {
  const file = join(JOBS, `${id}.json`)
  if (!existsSync(file)) return null
  return JSON.parse(readFileSync(file, 'utf8'))
}

function writeJob(job) { writeFileSync(join(JOBS, `${job.id}.json`), JSON.stringify(job, null, 2)) }

function running() {
  return readdirSync(JOBS).filter((f) => f.endsWith('.json'))
    .map((f) => JSON.parse(readFileSync(join(JOBS, f), 'utf8')))
    .filter((j) => j.status === 'running' || j.status === 'queued')
}

function startJob(args) {
  if (running().length >= MAX_RUNNING) throw new Error(`already ${MAX_RUNNING} jobs running`)
  if (!process.env.DAYTONA_TOKEN) throw new Error('DAYTONA_TOKEN is not configured')
  if (!process.env.DEEPSEEK_API_KEY) throw new Error('DEEPSEEK_API_KEY is not configured')
  if (!process.env.GH_TOKEN) throw new Error('GH_TOKEN is not configured')
  const id = `rc-${Date.now().toString(36)}`
  const job = {
    id,
    issue: Number(args.issue),
    repo: args.repo || process.env.REMOTE_CODER_REPO || 'roost-infra/roostbot',
    base: args.base || 'main',
    instructions: args.instructions || '',
    status: 'queued',
    createdAt: new Date().toISOString(),
  }
  writeJob(job)
  const log = join(LOGS, `${id}.log`)
  const out = spawn(process.execPath, [join(HERE, 'worker.mjs'), join(JOBS, `${id}.json`)], {
    detached: true, stdio: ['ignore', 'ignore', 'ignore'], env: process.env,
  })
  out.unref()
  return { job_id: id, status: 'queued', log }
}

const rl = createInterface({ input: process.stdin, crlfDelay: Infinity })
rl.on('line', async (line) => {
  if (!line.trim()) return
  let req
  try { req = JSON.parse(line) } catch { return }
  if (req.method === 'initialize') {
    return send({ jsonrpc: '2.0', id: req.id, result: {
      protocolVersion: '2024-11-05', capabilities: { tools: {} },
      serverInfo: { name: 'remote-coder', version: '0.1.0' },
    } })
  }
  if (req.method === 'tools/list') return send({ jsonrpc: '2.0', id: req.id, result: { tools } })
  if (req.method === 'tools/call') {
    const name = req.params?.name
    const a = req.params?.arguments ?? {}
    try {
      if (name === 'remote_coder_start') {
        const r = startJob(a)
        return send({ jsonrpc: '2.0', id: req.id, result: { content: [{ type: 'text', text: JSON.stringify(r) }] } })
      }
      if (name === 'remote_coder_status') {
        const job = readJob(String(a.job_id ?? ''))
        if (!job) throw new Error('job not found')
        const log = join(LOGS, `${job.id}.log`)
        const tail = existsSync(log) ? readFileSync(log, 'utf8').slice(-4000) : ''
        return send({ jsonrpc: '2.0', id: req.id, result: { content: [{ type: 'text', text: JSON.stringify({ ...job, log_tail: tail }) }] } })
      }
      if (name === 'remote_coder_list') {
        const limit = Number(a.limit ?? 10)
        const jobs = readdirSync(JOBS).filter((f) => f.endsWith('.json'))
          .map((f) => JSON.parse(readFileSync(join(JOBS, f), 'utf8')))
          .sort((x, y) => y.createdAt.localeCompare(x.createdAt)).slice(0, limit)
        return send({ jsonrpc: '2.0', id: req.id, result: { content: [{ type: 'text', text: JSON.stringify(jobs) }] } })
      }
      if (name === 'remote_coder_stop') {
        const job = readJob(String(a.job_id ?? ''))
        if (!job) throw new Error('job not found')
        if (job.sandboxId) {
          await fetch(`https://app.daytona.io/api/sandbox/${job.sandboxId}`, {
            method: 'DELETE', headers: { Authorization: `Bearer ${process.env.DAYTONA_TOKEN}` },
          }).catch(() => {})
        }
        job.status = 'stopped'
        writeJob(job)
        return send({ jsonrpc: '2.0', id: req.id, result: { content: [{ type: 'text', text: JSON.stringify({ job_id: job.id, status: 'stopped' }) }] } })
      }
      throw new Error(`unknown tool: ${name}`)
    } catch (err) {
      return send({ jsonrpc: '2.0', id: req.id, error: { code: -32603, message: String(err.message ?? err) } })
    }
  }
  if (req.id !== undefined) send({ jsonrpc: '2.0', id: req.id, error: { code: -32601, message: `Unknown method: ${req.method}` } })
})
