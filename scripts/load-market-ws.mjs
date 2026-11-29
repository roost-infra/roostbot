#!/usr/bin/env node
// 行情 WebSocket 压测：N 连接 × M symbols × T 秒。
//
// 打的是 `GET /ws/v1/market-data/{market}?symbols=a,b`（见
// docs/design/market-streaming.md）：每条连接订阅同一组 symbol，服务端按连接
// 合并刷出（100ms）后发 `tick`。脚本只当客户端，不关心部署是单实例还是
// 多实例——给几个 URL 就按连接轮转分配，因此同一份命令可以跑
// "A 单实例" 与 "A + B 双实例（共用 Redis）" 两组基线。
//
// 用法：
//   node scripts/load-market-ws.mjs --urls ws://127.0.0.1:8111
//   node scripts/load-market-ws.mjs --urls ws://127.0.0.1:8111,ws://127.0.0.1:8112
//
// 输出（`--json` 时为机器可读 JSON）：
//   - 连接数（成功 / 失败）、帧数（按类型）、每秒帧（总 / 每连接）；
//   - tick 延迟分位：服务端 `ts` → 客户端收到（只算 tick；同一台机器上时钟
//     偏差可忽略，跨机时这个数包含时钟差，读的时候要注明）；
//   - 首帧延迟：连上 → 第一帧（`snapshot`）到达；
//   - seq 异常：同一连接同一 symbol 的重复 / 倒退（at-most-once 下不该出现，
//     出现就是服务端合并或客户端读取的问题）；
//   - 错误（连接失败 / 非正常关闭）与服务端 `/status` 的连接数、`dropped_frames`。
//
// 退出码：0 正常跑完；1 没有任何连接成功或 0 帧（环境不对）；2 参数错误。
// 依赖：Node >= 22（全局 WebSocket / fetch），不引第三方包。

const args = process.argv.slice(2);
const flag = (name, fallback) => {
  const index = args.indexOf(name);
  return index >= 0 && args[index + 1] ? args[index + 1] : fallback;
};
const has = (name) => args.includes(name);

if (has('--help') || has('-h')) {
  console.log(`行情 WS 压测：N 连接 × M symbols × T 秒。

用法:
  node scripts/load-market-ws.mjs --urls <ws://host:port[,ws://host:port2]> [选项]

选项:
  --urls <list>            服务端地址，逗号分隔；连接按轮转分配到实例。
                           可只给 host:port / http://（脚本补默认路径）。
                           默认 ws://127.0.0.1:8099
  --connections <n>        连接数（默认 10）
  --symbols <list>         每条连接订阅的 symbol，逗号分隔（默认 AAPL,MSFT,NVDA,TSLA）
  --duration <sec>         测量时长，连接全部就绪后开始计时（默认 10）
  --ramp <ms>              连接之间的间隔，避免同一微秒全部握手（默认 5）
  --connect-timeout <sec>  单连接握手超时（默认 10）
  --token <token>          WS URL 上的 ?token=（默认不带）
  --label <text>           本次压测的名字，只用于输出
  --json                   只输出 JSON（给 CI / 结果表用）

例子:
  # 单实例 100 连接 × 8 symbol × 20s
  node scripts/load-market-ws.mjs --urls ws://127.0.0.1:8111 \\
    --connections 100 --symbols AAPL,MSFT,NVDA,TSLA,AMZN,GOOGL,META,AMD --duration 20

  # 双实例（共用同一个 Redis，poller 单写者）
  node scripts/load-market-ws.mjs --urls ws://127.0.0.1:8111,ws://127.0.0.1:8112 \\
    --connections 200 --symbols AAPL,MSFT,NVDA,TSLA,AMZN,GOOGL,META,AMD --duration 20

前置: Node >= 22（全局 WebSocket）；服务端 ROOSTBOT_MARKET_WS=1 且 /ws/v1/market-data/status
      回 enabled=true。脚本不会起服务、不会改服务端配置。`);
  process.exit(0);
}

// ---- 参数 ----

const parseList = (raw) =>
  raw
    .split(',')
    .map((item) => item.trim())
    .filter(Boolean);

const rawUrls = parseList(flag('--urls', 'ws://127.0.0.1:8099'));
const symbols = parseList(flag('--symbols', 'AAPL,MSFT,NVDA,TSLA'));
const connections = Number(flag('--connections', '10'));
const durationSec = Number(flag('--duration', '10'));
const rampMs = Number(flag('--ramp', '5'));
const connectTimeoutSec = Number(flag('--connect-timeout', '10'));
const token = flag('--token', '');
const label = flag('--label', '');
const jsonOnly = has('--json');

if (typeof WebSocket !== 'function' || typeof fetch !== 'function') {
  console.error('需要 Node >= 22（全局 WebSocket / fetch）');
  process.exit(2);
}
if (rawUrls.length === 0) {
  console.error('--urls 不能为空');
  process.exit(2);
}
if (!Number.isInteger(connections) || connections <= 0) {
  console.error('--connections 必须是正整数');
  process.exit(2);
}
if (!Number.isFinite(durationSec) || durationSec <= 0) {
  console.error('--duration 必须是正数（秒）');
  process.exit(2);
}
if (symbols.length === 0) {
  console.error('--symbols 不能为空');
  process.exit(2);
}

/** 把用户给的 base 补成 WS 端点（host:port / http(s) 也可以）。 */
function wsEndpoint(base) {
  const raw = /^[a-z]+:\/\//i.test(base) ? base : `ws://${base}`;
  const url = new URL(raw);
  if (url.protocol === 'http:') url.protocol = 'ws:';
  if (url.protocol === 'https:') url.protocol = 'wss:';
  if (url.protocol !== 'ws:' && url.protocol !== 'wss:') {
    throw new Error(`不支持的协议: ${url.protocol}（要 ws / wss）`);
  }
  if (url.pathname === '/' || url.pathname === '') {
    url.pathname = '/ws/v1/market-data/stock';
  }
  return url;
}

const endpoints = rawUrls.map((base) => {
  try {
    return wsEndpoint(base);
  } catch (err) {
    console.error(`--urls 里的 ${base} 不合法: ${err.message}`);
    process.exit(2);
  }
});

/** 订阅 URL：带上 symbols（首帧订阅集合）与可选 token。 */
function subscribeUrl(endpoint) {
  const url = new URL(endpoint);
  url.searchParams.set('symbols', symbols.join(','));
  if (token) url.searchParams.set('token', token);
  return url.toString();
}

/** 从 WS 端点推 `/status` 的 HTTP 地址（只用于前后各读一次观测值）。 */
function statusUrl(endpoint) {
  const url = new URL(endpoint);
  url.protocol = url.protocol === 'wss:' ? 'https:' : 'http:';
  url.pathname = '/ws/v1/market-data/status';
  url.search = '';
  return url.toString();
}

async function readStatus(endpoint) {
  try {
    const response = await fetch(statusUrl(endpoint), {
      signal: AbortSignal.timeout(3000),
    });
    if (!response.ok) return null;
    return await response.json();
  } catch {
    return null;
  }
}

// ---- 统计 ----

const startedAt = new Date();
const stats = {
  /** @type {Map<string, {connections: number, frames: number, ticks: number}>} */
  perInstance: new Map(),
  frames: 0,
  byType: Object.create(null),
  /** @type {number[]} */
  latencies: [],
  /** @type {number[]} */
  firstFrameLatencies: [],
  duplicates: 0,
  outOfOrder: 0,
  errors: 0,
  /** @type {Map<string, number>} */
  errorsByReason: new Map(),
  /** @type {Map<string, number>} connKey → last seq（只统计已测量阶段） */
  lastSeq: new Map(),
  opened: 0,
  failed: 0,
  /** @type {Map<string, number>} connKey → 打开的毫秒时刻 */
  openedAt: new Map(),
  measuring: false,
};

function noteError(reason) {
  stats.errors += 1;
  stats.errorsByReason.set(reason, (stats.errorsByReason.get(reason) ?? 0) + 1);
}

function percentile(values, p) {
  if (values.length === 0) return null;
  const sorted = [...values].sort((left, right) => left - right);
  const index = Math.min(sorted.length - 1, Math.max(0, Math.ceil((p / 100) * sorted.length) - 1));
  return sorted[index];
}

function summarizeLatency(values) {
  if (values.length === 0) {
    return { count: 0, p50: null, p90: null, p99: null, max: null, mean: null };
  }
  const sum = values.reduce((total, value) => total + value, 0);
  return {
    count: values.length,
    p50: percentile(values, 50),
    p90: percentile(values, 90),
    p99: percentile(values, 99),
    max: Math.max(...values),
    mean: sum / values.length,
  };
}

function instanceOf(index) {
  return endpoints[index % endpoints.length];
}

function ensureInstance(endpoint) {
  const key = endpoint.origin;
  let entry = stats.perInstance.get(key);
  if (!entry) {
    entry = { connections: 0, frames: 0, ticks: 0 };
    stats.perInstance.set(key, entry);
  }
  return entry;
}

// ---- 连接 ----

const sockets = [];

function openConnection(index) {
  return new Promise((resolve) => {
    const endpoint = instanceOf(index);
    const key = `c${index}`;
    let settled = false;
    let ws;
    try {
      ws = new WebSocket(subscribeUrl(endpoint));
    } catch (err) {
      stats.failed += 1;
      noteError(`connect: ${err.message}`);
      resolve();
      return;
    }
    ensureInstance(endpoint).connections += 1;
    sockets.push(ws);

    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      stats.failed += 1;
      noteError('connect timeout');
      try {
        ws.close();
      } catch {
        // ignore
      }
      resolve();
    }, connectTimeoutSec * 1000);

    ws.addEventListener('open', () => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      stats.opened += 1;
      stats.openedAt.set(key, Date.now());
      resolve();
    });

    ws.addEventListener('message', (event) => {
      let frame;
      try {
        frame = JSON.parse(String(event.data));
      } catch {
        noteError('unparseable frame');
        return;
      }
      const receivedAt = Date.now();
      // 压测客户端也要回心跳：跑超过 client_timeout（60s）时服务端会踢人。
      if (frame.type === 'ping') {
        try {
          ws.send(JSON.stringify({ type: 'pong' }));
        } catch {
          // ignore
        }
      }
      if (stats.measuring) {
        stats.frames += 1;
        const type = typeof frame.type === 'string' ? frame.type : 'unknown';
        stats.byType[type] = (stats.byType[type] ?? 0) + 1;
        const instance = ensureInstance(endpoint);
        instance.frames += 1;
        if (type === 'tick') {
          instance.ticks += 1;
          if (typeof frame.ts === 'number' && frame.symbol) {
            const latency = receivedAt - frame.ts;
            // 跨机时钟偏差可能给出负数：只收"合理的同一台机器"窗口。
            if (latency >= -5 && latency < 60_000) stats.latencies.push(latency);
            const seqKey = `${key}\u0000${frame.symbol}`;
            const last = stats.lastSeq.get(seqKey);
            if (typeof frame.seq === 'number') {
              if (last != null && frame.seq === last) stats.duplicates += 1;
              else if (last != null && frame.seq < last) stats.outOfOrder += 1;
              stats.lastSeq.set(seqKey, frame.seq);
            }
          }
        }
      }
      if (frame.type === 'snapshot') {
        // 首帧延迟：连上到第一帧（只记每条连接的第一帧）。
        const openedAt = stats.openedAt.get(key);
        if (openedAt != null) {
          stats.firstFrameLatencies.push(receivedAt - openedAt);
          stats.openedAt.delete(key);
        }
      }
    });

    ws.addEventListener('error', () => {
      // 浏览器 / undici 的 error 之后一定跟 close；close 里记原因。
    });

    ws.addEventListener('close', (event) => {
      // 测量期间被服务端异常关闭才算错误（正常收尾是 1000）。
      if (stats.measuring && event.code !== 1000 && event.code !== 1001) {
        noteError(`closed code=${event.code}`);
      }
    });
  });
}

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function main() {
  if (!jsonOnly) {
    console.log(`== 行情 WS 压测 ${label ? `[${label}] ` : ''}`);
    console.log(
      `实例: ${endpoints.map((endpoint) => endpoint.origin).join(' + ')}  ` +
        `连接: ${connections}  symbols/连接: ${symbols.length}  ` +
        `测量: ${durationSec}s`,
    );
  }

  const statusBefore = await Promise.all(endpoints.map(readStatus));

  for (let index = 0; index < connections; index += 1) {
    void openConnection(index);
    if (rampMs > 0) await sleep(rampMs);
  }

  // 等所有连接就绪（open / 失败），最多 connect-timeout 再多给 1s 余量。
  const settleDeadline = Date.now() + (connectTimeoutSec + 1) * 1000;
  while (stats.opened + stats.failed < connections && Date.now() < settleDeadline) {
    await sleep(20);
  }

  if (stats.opened === 0) {
    console.error('没有任何连接成功：检查服务端是否在跑、ROOSTBOT_MARKET_WS=1、URL 是否正确');
    process.exit(1);
  }

  // 测量窗口从"连接就绪"开始，之前的握手帧不计入帧率 / 延迟。
  stats.measuring = true;
  const measureStart = Date.now();
  await sleep(durationSec * 1000);
  stats.measuring = false;
  const elapsedSec = (Date.now() - measureStart) / 1000;

  for (const ws of sockets) {
    try {
      ws.close(1000, 'load done');
    } catch {
      // ignore
    }
  }
  await sleep(300);

  const statusAfter = await Promise.all(endpoints.map(readStatus));

  const latency = summarizeLatency(stats.latencies);
  const firstFrame = summarizeLatency(stats.firstFrameLatencies);
  const round = (value) => (value == null ? null : Math.round(value * 10) / 10);
  const perInstance = [...stats.perInstance.entries()].map(([url, entry]) => ({
    url,
    connections: entry.connections,
    frames: entry.frames,
    ticks: entry.ticks,
    fps: round(entry.frames / elapsedSec),
  }));

  const result = {
    label,
    startedAt: startedAt.toISOString(),
    durationSec: round(elapsedSec),
    endpoints: endpoints.map((endpoint) => endpoint.origin),
    symbols,
    connections: {
      requested: connections,
      opened: stats.opened,
      failed: connections - stats.opened,
    },
    frames: {
      total: stats.frames,
      byType: stats.byType,
      fps: round(stats.frames / elapsedSec),
      fpsPerConnection: round(stats.frames / elapsedSec / Math.max(stats.opened, 1)),
    },
    latencyMs: {
      count: latency.count,
      p50: round(latency.p50),
      p90: round(latency.p90),
      p99: round(latency.p99),
      max: round(latency.max),
      mean: round(latency.mean),
    },
    firstFrameMs: {
      count: firstFrame.count,
      p50: round(firstFrame.p50),
      p90: round(firstFrame.p90),
      p99: round(firstFrame.p99),
      max: round(firstFrame.max),
    },
    seq: {
      duplicates: stats.duplicates,
      outOfOrder: stats.outOfOrder,
    },
    errors: {
      count: stats.errors,
      byReason: Object.fromEntries(stats.errorsByReason),
    },
    perInstance,
    server: {
      before: statusBefore,
      after: statusAfter,
    },
  };

  if (jsonOnly) {
    console.log(JSON.stringify(result, null, 2));
  } else {
    console.log(`连接: 成功 ${stats.opened}/${connections}，失败 ${result.connections.failed}`);
    console.log(
      `帧: ${stats.frames}（${Object.entries(stats.byType)
        .map(([type, count]) => `${type} ${count}`)
        .join(' / ')}）` +
        `  帧率: ${result.frames.fps}/s（每连接 ${result.frames.fpsPerConnection}/s）`,
    );
    console.log(
      `tick 延迟: p50=${result.latencyMs.p50}ms p90=${result.latencyMs.p90}ms ` +
        `p99=${result.latencyMs.p99}ms max=${result.latencyMs.max}ms（${latency.count} 个样本）`,
    );
    console.log(
      `首帧延迟: p50=${result.firstFrameMs.p50}ms p90=${result.firstFrameMs.p90}ms ` +
        `p99=${result.firstFrameMs.p99}ms（${firstFrame.count} 个样本）`,
    );
    console.log(
      `seq: 重复 ${stats.duplicates} / 倒退 ${stats.outOfOrder}  ` +
        `错误: ${stats.errors}${stats.errors ? `（${JSON.stringify(result.errors.byReason)}）` : ''}`,
    );
    for (const instance of perInstance) {
      console.log(
        `  ${instance.url}: 连接 ${instance.connections}，帧 ${instance.frames}，tick ${instance.ticks}，${instance.fps}/s`,
      );
    }
    for (const [index, status] of statusAfter.entries()) {
      if (status) {
        console.log(
          `  服务端 ${endpoints[index].origin}: connections=${status.connections} ` +
            `dropped_frames=${status.dropped_frames ?? '?'}`,
        );
      }
    }
  }

  if (stats.frames === 0) {
    console.error('测量窗口内 0 帧：检查 symbols 是否被服务端接受、poller 是否在拉上游');
    process.exit(1);
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
