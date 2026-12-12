/**
 * Items → a turn-grouped ledger.
 *
 * Timing is copied only from fields the record itself carries (`created_at` /
 * `started_at`, `ended_at` / `finished_at`, `duration_ms`) or, for a spawn
 * whose child run published ledger bounds, from that run's `startedAtMs` /
 * `finishedAtMs`. A missing clock stays missing. An in-progress record keeps
 * a start when one was recorded and never receives an end or a duration.
 */
import {
  asNumber,
  asRecord,
  asString,
  itemText,
  itemType,
  type RoostbotItem,
} from '@/lib/roostbot/frames';
import type { TurnUsage } from './source';

export type TrajectoryKind =
  | 'user'
  | 'assistant'
  | 'reasoning'
  | 'tool'
  | 'compaction'
  | 'summary'
  | 'system'
  | 'approval'
  | 'error'
  | 'plan'
  | 'command'
  | 'subagent'
  | 'artifact'
  | 'other';

export type TrajectoryStatus = 'started' | 'completed' | 'failed';

/** Token counts recorded for a nested subagent, not for one of its tool calls. */
export interface SubagentUsage {
  inputTokens: number;
  outputTokens: number;
  scope: 'subagent';
}

export interface TrajectoryRecord {
  id: string;
  index: number;
  turnId: string;
  turnIndex: number;
  kind: TrajectoryKind;
  status: TrajectoryStatus;
  title: string;
  preview: string;
  input?: string;
  output?: string;
  parentId?: string;
  depth: number;
  /** Epoch ms, only when the record named a start. */
  startedAtMs?: number;
  /** Epoch ms, only when the record named an end. Never set while in progress. */
  endedAtMs?: number;
  /** Milliseconds, only when a duration or both bounds were recorded. */
  durationMs?: number;
  imageCount?: number;
  usage?: SubagentUsage;
  inProgress: boolean;
}

export interface TrajectoryTurn {
  id: string;
  index: number;
  records: TrajectoryRecord[];
  usage?: TurnUsage;
}

export interface TrajectoryModel {
  turns: TrajectoryTurn[];
  records: TrajectoryRecord[];
}

/** A child task the parent tool call already resolved in the open session. */
export interface NestedFacts {
  callId: string;
  messages: readonly Record<string, unknown>[];
  tokenUsage?: { input: number; output: number };
  /** Ledger start of the child run, when the run row recorded one. */
  startedAtMs?: number;
  /** Ledger finish of the child run. Absent while that run is open. */
  finishedAtMs?: number;
}

const SKIPPED = new Set(['provider_opaque', 'series_marker']);

export function projectTrajectory(
  items: readonly RoostbotItem[],
  turnUsage: ReadonlyMap<string, TurnUsage> = new Map(),
  nested: readonly NestedFacts[] = [],
): TrajectoryModel {
  const nestedByCall = new Map(nested.map((facts) => [facts.callId, facts]));
  const turns: TrajectoryTurn[] = [];
  const byTurn = new Map<string, TrajectoryTurn>();
  const records: TrajectoryRecord[] = [];

  const push = (turn: TrajectoryTurn, record: Omit<TrajectoryRecord, 'index' | 'turnIndex' | 'turnId'> & { turnId?: string }) => {
    const full: TrajectoryRecord = {
      ...record,
      turnId: turn.id,
      turnIndex: turn.index,
      index: records.length,
    };
    turn.records.push(full);
    records.push(full);
  };

  const consumed = pairedResultIndexes(items);
  items.forEach((item, index) => {
    if (!item?.turn_id || SKIPPED.has(itemType(item)) || consumed.has(index)) return;
    let turn = byTurn.get(item.turn_id);
    if (!turn) {
      turn = {
        id: item.turn_id,
        index: turns.length + 1,
        records: [],
        ...(turnUsage.get(item.turn_id) ? { usage: turnUsage.get(item.turn_id) } : {}),
      };
      turns.push(turn);
      byTurn.set(item.turn_id, turn);
    }
    if (itemType(item) === 'tool_call') {
      const callId = asString(item.call_id) ?? item.id;
      const result = resultFor(items, index, item.turn_id, callId);
      const tool = toolRecord(item, result);
      const facts = nestedByCall.get(callId);
      push(turn, facts ? applyRunBounds(tool, facts) : tool);
      if (facts) {
        for (const child of nestedRecords(tool.id, facts)) push(turn, child);
      }
      return;
    }
    if (itemType(item) === 'tool_result') {
      push(turn, toolRecord(undefined, item));
      return;
    }
    const row = recordFromItem(item);
    if (row) push(turn, row);
  });

  return { turns, records };
}

export type OverviewSelection =
  | { kind: 'time'; startMs: number; endMs: number }
  | { kind: 'order'; from: number; to: number }
  | null;

/** Records a time-range or an order-range keeps. Untimed rows are outside a time range. */
export function recordsInSelection(
  records: readonly TrajectoryRecord[],
  selection: OverviewSelection,
): TrajectoryRecord[] {
  if (!selection) return [...records];
  if (selection.kind === 'order') {
    const from = Math.min(selection.from, selection.to);
    const to = Math.max(selection.from, selection.to);
    return records.filter((record) => record.index >= from && record.index <= to);
  }
  const { startMs, endMs } = selection;
  return records.filter((record) => {
    if (record.startedAtMs === undefined) return false;
    const end = record.endedAtMs ?? record.startedAtMs;
    return end >= startMs && record.startedAtMs <= endMs;
  });
}

/** The turns that still have a selected record, usage included. */
export function turnsOf(records: readonly TrajectoryRecord[], model: TrajectoryModel): TrajectoryTurn[] {
  const ids = new Set(records.map((record) => record.turnId));
  return model.turns
    .filter((turn) => ids.has(turn.id))
    .map((turn) => ({ ...turn, records: records.filter((record) => record.turnId === turn.id) }));
}

/** Indexes of tool results that belong on an earlier call in the same turn. */
function pairedResultIndexes(items: readonly RoostbotItem[]): Set<number> {
  const paired = new Set<number>();
  items.forEach((item, index) => {
    if (itemType(item) !== 'tool_call') return;
    const callId = asString(item.call_id) ?? item.id;
    const resultAt = resultIndex(items, index, item.turn_id, callId);
    if (resultAt >= 0) paired.add(resultAt);
  });
  return paired;
}

function resultFor(
  items: readonly RoostbotItem[],
  callIndex: number,
  turnId: string,
  callId: string,
): RoostbotItem | undefined {
  const index = resultIndex(items, callIndex, turnId, callId);
  return index >= 0 ? items[index] : undefined;
}

/** The next matching result in this turn, or -1. A later turn does not count. */
function resultIndex(items: readonly RoostbotItem[], callIndex: number, turnId: string, callId: string): number {
  for (let index = callIndex + 1; index < items.length; index += 1) {
    const candidate = items[index];
    if (!candidate || candidate.turn_id !== turnId) return -1;
    if (itemType(candidate) === 'tool_result' && (asString(candidate.call_id) ?? '') === callId) return index;
  }
  return -1;
}

function recordFromItem(item: RoostbotItem): Omit<TrajectoryRecord, 'index' | 'turnIndex'> | null {
  const type = itemType(item);
  const text = itemText(item);
  const timing = timingOf(item);
  const base = {
    id: item.id,
    turnId: item.turn_id,
    status: timing.status,
    inProgress: timing.inProgress,
    depth: 0,
    preview: oneLine(text),
    ...(timing.startedAtMs !== undefined ? { startedAtMs: timing.startedAtMs } : {}),
    ...(timing.endedAtMs !== undefined ? { endedAtMs: timing.endedAtMs } : {}),
    ...(timing.durationMs !== undefined ? { durationMs: timing.durationMs } : {}),
  };
  switch (type) {
    case 'user_message': {
      const imageCount = Array.isArray(item.images) ? item.images.length : 0;
      return {
        ...base,
        kind: 'user',
        title: 'user',
        input: text,
        preview: oneLine(text) || (imageCount > 0 ? String(imageCount) : ''),
        ...(imageCount > 0 ? { imageCount } : {}),
      };
    }
    case 'agent_message':
      return { ...base, kind: 'assistant', title: 'assistant', output: text };
    case 'reasoning':
      return { ...base, kind: 'reasoning', title: 'reasoning', output: text };
    case 'system_message':
      return { ...base, kind: 'system', title: 'system', output: text };
    case 'summary':
      return { ...base, kind: 'summary', title: 'summary', output: text };
    case 'error':
      return { ...base, kind: 'error', title: 'error', output: asString(item.message) ?? text };
    case 'compaction':
      return compactionRecord(item, base);
    case 'approval_request':
      return approvalRecord(item, base);
    case 'plan':
      return planRecord(item, base);
    case 'command_output':
      return commandRecord(item, base);
    case 'sub_agent_result':
      return {
        ...base,
        kind: 'subagent',
        title: 'subagent',
        output: asString(item.summary) ?? '',
        preview: oneLine(asString(item.summary) ?? ''),
      };
    case 'artifact':
      return {
        ...base,
        kind: 'artifact',
        title: asString(item.artifact_type) || 'artifact',
        output: formatArgs(item.payload),
        preview: asString(item.artifact_type) || asString(item.artifact_id) || '',
      };
    default:
      return { ...base, kind: 'other', title: type || 'record', output: text };
  }
}

function toolRecord(call: RoostbotItem | undefined, result: RoostbotItem | undefined): Omit<TrajectoryRecord, 'index' | 'turnIndex'> {
  const anchor = call ?? result!;
  const name = asString(call?.name) ?? asString(result?.name) ?? 'tool';
  const args = formatArgs(call?.args);
  const previewText = asString(result?.preview) ?? '';
  const failed = result?.ok === false || result?.status === 'failed';
  const inProgress = !result && call?.status === 'started';
  const status: TrajectoryStatus = failed ? 'failed' : inProgress ? 'started' : 'completed';
  const timing = timingOf(anchor, { inProgress });
  return {
    id: call?.id ?? result!.id,
    turnId: anchor.turn_id,
    kind: 'tool',
    status,
    title: name,
    preview: oneLine(previewText) || oneLine(args ?? '') || name,
    depth: 0,
    inProgress,
    ...(args !== undefined ? { input: args } : {}),
    ...(previewText ? { output: previewText } : {}),
    ...(timing.startedAtMs !== undefined ? { startedAtMs: timing.startedAtMs } : {}),
    ...(timing.endedAtMs !== undefined ? { endedAtMs: timing.endedAtMs } : {}),
    ...(timing.durationMs !== undefined ? { durationMs: timing.durationMs } : {}),
  };
}

function applyRunBounds(
  tool: Omit<TrajectoryRecord, 'index' | 'turnIndex'>,
  facts: NestedFacts,
): Omit<TrajectoryRecord, 'index' | 'turnIndex'> {
  const usage = facts.tokenUsage && (facts.tokenUsage.input > 0 || facts.tokenUsage.output > 0)
    ? {
      usage: {
        inputTokens: facts.tokenUsage.input,
        outputTokens: facts.tokenUsage.output,
        scope: 'subagent' as const,
      },
    }
    : {};
  if (tool.startedAtMs !== undefined || facts.startedAtMs === undefined) return { ...tool, ...usage };
  const finished = facts.finishedAtMs;
  const open = tool.inProgress || finished === undefined || finished < facts.startedAtMs;
  return {
    ...tool,
    ...usage,
    startedAtMs: facts.startedAtMs,
    ...(open ? {} : { endedAtMs: finished, durationMs: finished! - facts.startedAtMs }),
  };
}

function nestedRecords(parentId: string, facts: NestedFacts): Array<Omit<TrajectoryRecord, 'index' | 'turnIndex'>> {
  const rows: Array<Omit<TrajectoryRecord, 'index' | 'turnIndex'>> = [];
  facts.messages.forEach((message, messageIndex) => {
    const role = asString(message.role);
    const messageId = asString(message.id) ?? `${parentId}:${messageIndex}`;
    if (role === 'user') {
      const text = asString(message.content) ?? '';
      if (text) rows.push(child(parentId, `${messageId}:user`, 'user', 'user', text, undefined, false));
      return;
    }
    if (role !== 'assistant') return;
    const text = assistantText(message);
    if (text) rows.push(child(parentId, `${messageId}:assistant`, 'assistant', 'assistant', undefined, text, false));
    const reasoning = reasoningText(message);
    if (reasoning) rows.push(child(parentId, `${messageId}:reasoning`, 'reasoning', 'reasoning', undefined, reasoning, false));
    for (const tool of toolProcesses(message)) {
      rows.push(child(
        parentId,
        `${messageId}:tool:${tool.id}`,
        'tool',
        tool.name,
        tool.args,
        tool.output,
        tool.inProgress,
        tool.failed,
      ));
    }
  });
  return rows;
}

function child(
  parentId: string,
  id: string,
  kind: TrajectoryKind,
  title: string,
  input: string | undefined,
  output: string | undefined,
  inProgress: boolean,
  failed = false,
): Omit<TrajectoryRecord, 'index' | 'turnIndex'> {
  const text = output || input || '';
  return {
    id,
    turnId: '',
    kind,
    status: failed ? 'failed' : inProgress ? 'started' : 'completed',
    title,
    preview: oneLine(text) || title,
    depth: 1,
    parentId,
    inProgress,
    ...(input !== undefined ? { input } : {}),
    ...(output !== undefined ? { output } : {}),
  };
}

function toolProcesses(message: Record<string, unknown>): Array<{
  id: string;
  name: string;
  args?: string;
  output?: string;
  inProgress: boolean;
  failed: boolean;
  order: number;
}> {
  const processes = asRecord(message.toolCallProcesses);
  return Object.entries(processes).map(([id, raw]) => {
    const proc = asRecord(raw);
    const call = asRecord(proc.toolCall);
    const result = asRecord(proc.toolCallResult);
    const args = formatArgs(call.args ?? call.arguments);
    const output = asString(result.content);
    return {
      id,
      name: asString(proc.toolName) || 'tool',
      ...(args !== undefined ? { args } : {}),
      ...(output !== undefined ? { output } : {}),
      inProgress: proc.isInProgress === true && proc.isComplete !== true,
      failed: proc.isFailed === true,
      order: asNumber(proc.order) ?? 0,
    };
  }).sort((a, b) => a.order - b.order);
}

function assistantText(message: Record<string, unknown>): string {
  const direct = asString(message.content);
  if (direct) return direct;
  const segments = Array.isArray(message.contentSegments) ? message.contentSegments : [];
  return segments.map((segment) => {
    const record = asRecord(segment);
    return record.type === 'text' ? asString(record.content) ?? '' : '';
  }).filter(Boolean).join('');
}

function reasoningText(message: Record<string, unknown>): string {
  const processes = asRecord(message.reasoningProcesses);
  return Object.values(processes).map((raw) => asString(asRecord(raw).content) ?? '').filter(Boolean).join('\n');
}

function compactionRecord(
  item: RoostbotItem,
  base: { id: string; turnId: string; status: TrajectoryStatus; inProgress: boolean; depth: number; preview: string; startedAtMs?: number; endedAtMs?: number; durationMs?: number },
): Omit<TrajectoryRecord, 'index' | 'turnIndex'> {
  const before = asNumber(item.tokens_before);
  const after = asNumber(item.tokens_after);
  const dropped = asNumber(item.dropped_turns);
  const strategy = asString(item.strategy) ?? '';
  const parts = [
    strategy,
    before !== undefined ? String(before) : '',
    after !== undefined ? String(after) : '',
    dropped !== undefined ? String(dropped) : '',
  ].filter(Boolean);
  return {
    ...base,
    kind: 'compaction',
    title: strategy || 'compaction',
    preview: parts.join(' · '),
    ...(before !== undefined || dropped !== undefined
      ? { input: [before !== undefined ? `tokens_before ${before}` : '', dropped !== undefined ? `dropped_turns ${dropped}` : ''].filter(Boolean).join('\n') }
      : {}),
    ...(after !== undefined ? { output: `tokens_after ${after}` } : {}),
  };
}

function approvalRecord(
  item: RoostbotItem,
  base: { id: string; turnId: string; status: TrajectoryStatus; inProgress: boolean; depth: number; preview: string; startedAtMs?: number; endedAtMs?: number; durationMs?: number },
): Omit<TrajectoryRecord, 'index' | 'turnIndex'> {
  const reason = asString(item.reason) ?? '';
  const decision = asString(item.decision);
  const action = asString(item.action) ?? '';
  return {
    ...base,
    kind: 'approval',
    title: action || 'approval',
    preview: oneLine(decision ? `${decision}: ${reason}` : reason),
    ...(reason ? { input: reason } : {}),
    ...(decision ? { output: decision } : {}),
    ...(!decision && item.status === 'started' ? { inProgress: true, status: 'started' as const } : {}),
  };
}

function planRecord(
  item: RoostbotItem,
  base: { id: string; turnId: string; status: TrajectoryStatus; inProgress: boolean; depth: number; preview: string; startedAtMs?: number; endedAtMs?: number; durationMs?: number },
): Omit<TrajectoryRecord, 'index' | 'turnIndex'> {
  const steps = Array.isArray(item.steps) ? item.steps : [];
  const lines = steps.map((step) => {
    const record = asRecord(step);
    const label = asString(record.step) ?? '';
    const status = asString(record.status) ?? '';
    return [status, label].filter(Boolean).join(' ');
  }).filter(Boolean);
  return {
    ...base,
    kind: 'plan',
    title: 'plan',
    preview: oneLine(lines[0] ?? ''),
    ...(lines.length > 0 ? { output: lines.join('\n') } : {}),
  };
}

function commandRecord(
  item: RoostbotItem,
  base: { id: string; turnId: string; status: TrajectoryStatus; inProgress: boolean; depth: number; preview: string; startedAtMs?: number; endedAtMs?: number; durationMs?: number },
): Omit<TrajectoryRecord, 'index' | 'turnIndex'> {
  const status = asString(item.status) ?? base.status;
  const tail = asString(item.stdout_tail) ?? '';
  const running = status === 'running' || item.still_running === true;
  return {
    ...base,
    kind: 'command',
    title: 'command',
    status: running ? 'started' : status === 'failed' || status === 'killed' ? 'failed' : 'completed',
    inProgress: running,
    preview: oneLine(tail) || status,
    ...(tail ? { output: tail } : {}),
    // A command row's `status` string is the job state, not ItemStatus, and
    // the item clock (if any) was already copied. An open job has no duration.
    ...(running ? { endedAtMs: undefined, durationMs: undefined } : {}),
  };
}

interface Timing {
  status: TrajectoryStatus;
  inProgress: boolean;
  startedAtMs?: number;
  endedAtMs?: number;
  durationMs?: number;
}

function timingOf(item: RoostbotItem, override?: { inProgress: boolean }): Timing {
  const status: TrajectoryStatus = item.status === 'failed'
    ? 'failed'
    : item.status === 'started'
      ? 'started'
      : 'completed';
  const inProgress = override?.inProgress ?? status === 'started';
  const startedAtMs = instant(item.created_at) ?? instant(item.started_at);
  if (inProgress) {
    return { status: 'started', inProgress: true, ...(startedAtMs !== undefined ? { startedAtMs } : {}) };
  }
  const endedAtMs = instant(item.ended_at) ?? instant(item.finished_at);
  const explicit = asNumber(item.duration_ms);
  const durationMs = explicit !== undefined && explicit >= 0
    ? explicit
    : startedAtMs !== undefined && endedAtMs !== undefined && endedAtMs >= startedAtMs
      ? endedAtMs - startedAtMs
      : undefined;
  return {
    status,
    inProgress: false,
    ...(startedAtMs !== undefined ? { startedAtMs } : {}),
    ...(endedAtMs !== undefined ? { endedAtMs } : {}),
    ...(durationMs !== undefined ? { durationMs } : {}),
  };
}

function instant(value: unknown): number | undefined {
  if (typeof value === 'number' && Number.isFinite(value)) return value;
  if (typeof value === 'string' && value) {
    const ms = Date.parse(value);
    return Number.isFinite(ms) ? ms : undefined;
  }
  return undefined;
}

function formatArgs(value: unknown): string | undefined {
  if (value === undefined || value === null) return undefined;
  if (typeof value === 'string') return value;
  try {
    return JSON.stringify(value);
  } catch {
    return undefined;
  }
}

function oneLine(text: string): string {
  const line = text.split('\n').map((part) => part.trim()).find(Boolean);
  return line ?? '';
}
