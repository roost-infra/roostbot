/**
 * Thread items plus the turn usage a live `turn_completed` frame recorded.
 *
 * Items on the wire have id, turn_id, status, an optional seq, and a payload.
 * They do not carry a clock. This module never stamps one. A delta after a
 * record has already completed is ignored, so a run's replay from seq 0 cannot
 * prepend the final text a second time.
 */
import {
  asNumber,
  asRecord,
  asString,
  itemText,
  type RoostbotFrameWithEvent,
  type RoostbotItem,
  type RoostbotItemStatus,
} from '@/lib/roostbot/frames';

/** Usage a `turn_completed` frame actually carried. Absent fields stay absent. */
export interface TurnUsage {
  inputTokens: number;
  outputTokens: number;
  cacheReadTokens?: number;
  cacheWriteTokens?: number;
  /**
   * Model time in milliseconds. Omitted when `model_ms` is missing or 0:
   * 0 is the default for a run that never stored a duration, not a measured
   * zero.
   */
  modelMs?: number;
}

export interface TrajectorySource {
  readonly items: ReadonlyMap<string, RoostbotItem>;
  readonly arrival: ReadonlyMap<string, number>;
  readonly nextArrival: number;
  readonly turnUsage: ReadonlyMap<string, TurnUsage>;
}

const EMPTY_SOURCE: TrajectorySource = {
  items: new Map(),
  arrival: new Map(),
  nextArrival: 0,
  turnUsage: new Map(),
};

export function emptySource(): TrajectorySource {
  return EMPTY_SOURCE;
}

const FRAME_TYPES = new Set([
  'item_started',
  'item_delta',
  'item_updated',
  'item_completed',
  'turn_completed',
]);

/** A parsed SSE payload this ledger knows how to apply. Anything else is ignored. */
export function isTrajectoryFrame(payload: unknown): payload is RoostbotFrameWithEvent {
  if (!payload || typeof payload !== 'object' || Array.isArray(payload)) return false;
  const frame = payload as Record<string, unknown>;
  const type = asString(frame.event) ?? asString(frame.type);
  return typeof frame.thread_id === 'string' && frame.thread_id.length > 0 && !!type && FRAME_TYPES.has(type);
}

export function applyFrame(source: TrajectorySource, frame: RoostbotFrameWithEvent): TrajectorySource {
  const type = asString(frame.event) ?? asString(frame.type) ?? '';
  if (type === 'turn_completed') return applyTurnCompleted(source, frame);
  if (type === 'item_delta') return applyDelta(source, frame);
  if (type === 'item_started' || type === 'item_updated' || type === 'item_completed') {
    const item = asItem(frame.item);
    if (!item) return source;
    return putItem(source, item, type === 'item_started');
  }
  return source;
}

/**
 * Persisted rows under a live overlay.
 *
 * A completed history row is kept when the live copy is still `started`:
 * that is a replay of `item_started`, not a new edit. A later `item_completed`
 * replaces it. Seq from whichever side recorded one is kept.
 */
export function overlayItems(history: readonly RoostbotItem[], live: TrajectorySource): RoostbotItem[] {
  const merged = new Map<string, { item: RoostbotItem; arrival: number }>();
  history.forEach((item, index) => {
    if (item.id) merged.set(item.id, { item, arrival: index });
  });
  for (const item of live.items.values()) {
    const prev = merged.get(item.id);
    const liveArrival = live.arrival.get(item.id) ?? 0;
    if (!prev) {
      merged.set(item.id, { item, arrival: history.length + liveArrival });
      continue;
    }
    const seq = typeof item.seq === 'number' ? item.seq : prev.item.seq;
    if (isSettled(prev.item.status) && item.status === 'started') {
      const kept = seq === prev.item.seq ? prev.item : { ...prev.item, seq };
      merged.set(item.id, { item: kept, arrival: prev.arrival });
      continue;
    }
    const next = seq === item.seq ? item : { ...item, seq };
    merged.set(item.id, { item: next, arrival: prev.arrival });
  }
  return [...merged.values()]
    .sort((a, b) => compareItems(a.item, b.item, a.arrival, b.arrival))
    .map((entry) => entry.item);
}

/** Older page first, then the page already on screen. The screen wins on id. */
export function unionItems(older: readonly RoostbotItem[], newer: readonly RoostbotItem[]): RoostbotItem[] {
  return overlayItems(older, {
    items: new Map(newer.map((item) => [item.id, item])),
    arrival: new Map(newer.map((item, index) => [item.id, index])),
    nextArrival: newer.length,
    turnUsage: new Map(),
  });
}

function applyDelta(source: TrajectorySource, frame: RoostbotFrameWithEvent): TrajectorySource {
  const id = asString(frame.item_id);
  const delta = typeof frame.delta === 'string' ? frame.delta : '';
  if (!id || !delta) return source;
  const prev = source.items.get(id);
  // A delta names no turn. Without the item that opened it there is nowhere
  // to put the text, and a settled record already has its final text.
  if (!prev || isSettled(prev.status)) return source;
  const kind = asString(frame.kind) || prev.type;
  const next: RoostbotItem = { ...prev, status: 'started', type: kind, text: itemText(prev) + delta };
  return putItem(source, next, false);
}

function applyTurnCompleted(source: TrajectorySource, frame: RoostbotFrameWithEvent): TrajectorySource {
  const turnId = asString(frame.turn_id);
  const usage = parseTurnUsage(frame.usage);
  if (!turnId || !usage) return source;
  const prev = source.turnUsage.get(turnId);
  if (prev && sameUsage(prev, usage)) return source;
  const turnUsage = new Map(source.turnUsage);
  turnUsage.set(turnId, usage);
  return { ...source, turnUsage };
}

function parseTurnUsage(value: unknown): TurnUsage | null {
  if (!value || typeof value !== 'object' || Array.isArray(value)) return null;
  const record = value as Record<string, unknown>;
  const input = asNumber(record.input_tokens);
  const output = asNumber(record.output_tokens);
  if (input === undefined && output === undefined) return null;
  const cacheRead = asNumber(record.cache_read_tokens);
  const cacheWrite = asNumber(record.cache_write_tokens);
  const modelMs = asNumber(record.model_ms);
  return {
    inputTokens: input ?? 0,
    outputTokens: output ?? 0,
    ...(cacheRead !== undefined ? { cacheReadTokens: cacheRead } : {}),
    ...(cacheWrite !== undefined ? { cacheWriteTokens: cacheWrite } : {}),
    ...(modelMs !== undefined && modelMs > 0 ? { modelMs } : {}),
  };
}

function sameUsage(a: TurnUsage, b: TurnUsage): boolean {
  return a.inputTokens === b.inputTokens
    && a.outputTokens === b.outputTokens
    && a.cacheReadTokens === b.cacheReadTokens
    && a.cacheWriteTokens === b.cacheWriteTokens
    && a.modelMs === b.modelMs;
}

function asItem(value: unknown): RoostbotItem | null {
  const record = asRecord(value);
  const id = asString(record.id);
  const turnId = asString(record.turn_id);
  const status = asString(record.status);
  const type = asString(record.type);
  if (!id || !turnId || !type) return null;
  if (status !== 'started' && status !== 'completed' && status !== 'failed') return null;
  return record as unknown as RoostbotItem;
}

function putItem(source: TrajectorySource, item: RoostbotItem, opening: boolean): TrajectorySource {
  const prev = source.items.get(item.id);
  if (opening && prev && isSettled(prev.status)) return source;
  const seq = typeof item.seq === 'number' ? item.seq : prev?.seq;
  const next: RoostbotItem = seq === item.seq ? item : { ...item, seq };
  if (prev && JSON.stringify(prev) === JSON.stringify(next)) return source;
  const items = new Map(source.items);
  items.set(item.id, next);
  let arrival: ReadonlyMap<string, number> = source.arrival;
  let nextArrival = source.nextArrival;
  if (!source.arrival.has(item.id)) {
    const copied = new Map(source.arrival);
    copied.set(item.id, nextArrival);
    arrival = copied;
    nextArrival += 1;
  }
  return { ...source, items, arrival, nextArrival };
}

function isSettled(status: RoostbotItemStatus | string): boolean {
  return status === 'completed' || status === 'failed';
}

function compareItems(a: RoostbotItem, b: RoostbotItem, arrivalA: number, arrivalB: number): number {
  const seqA = typeof a.seq === 'number' ? a.seq : Number.POSITIVE_INFINITY;
  const seqB = typeof b.seq === 'number' ? b.seq : Number.POSITIVE_INFINITY;
  if (seqA !== seqB) return seqA - seqB;
  return arrivalA - arrivalB;
}
