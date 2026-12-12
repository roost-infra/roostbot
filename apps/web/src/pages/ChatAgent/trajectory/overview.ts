/**
 * Geometry for the time overview.
 *
 * A mark is placed only at a recorded start. Its bar runs to a recorded end.
 * A mark with no end is a point: the overview does not stretch it to "now"
 * or to the next record.
 */
import type { TrajectoryRecord } from './project';

export interface TimeDomain {
  startMs: number;
  endMs: number;
}

export interface OverviewMark {
  recordId: string;
  index: number;
  label: string;
  startMs?: number;
  endMs?: number;
}

export function marksOf(records: readonly TrajectoryRecord[]): OverviewMark[] {
  return records.map((record) => ({
    recordId: record.id,
    index: record.index,
    label: record.title,
    ...(record.startedAtMs !== undefined ? { startMs: record.startedAtMs } : {}),
    ...(record.endedAtMs !== undefined ? { endMs: record.endedAtMs } : {}),
  }));
}

export function domainOf(marks: readonly OverviewMark[]): TimeDomain | null {
  let start = Number.POSITIVE_INFINITY;
  let end = Number.NEGATIVE_INFINITY;
  for (const mark of marks) {
    if (mark.startMs === undefined) continue;
    start = Math.min(start, mark.startMs);
    end = Math.max(end, mark.endMs ?? mark.startMs);
  }
  if (!Number.isFinite(start) || !Number.isFinite(end)) return null;
  return { startMs: start, endMs: end };
}

export function xOf(ms: number, domain: TimeDomain, width: number): number {
  if (width <= 0) return 0;
  const span = domain.endMs - domain.startMs;
  if (span <= 0) return width / 2;
  return ((ms - domain.startMs) / span) * width;
}

export function msAt(x: number, domain: TimeDomain, width: number): number {
  if (width <= 0) return domain.startMs;
  const span = domain.endMs - domain.startMs;
  if (span <= 0) return domain.startMs;
  const ratio = Math.min(1, Math.max(0, x / width));
  return domain.startMs + ratio * span;
}

/** Zoom the visible domain around `anchorRatio` (0..1). A zero-width domain stays put. */
export function zoomDomain(domain: TimeDomain, factor: number, anchorRatio: number): TimeDomain {
  const span = domain.endMs - domain.startMs;
  if (span <= 0 || !Number.isFinite(factor) || factor <= 0) return domain;
  const ratio = Math.min(1, Math.max(0, anchorRatio));
  const next = span * factor;
  const anchor = domain.startMs + span * ratio;
  return { startMs: anchor - next * ratio, endMs: anchor + next * (1 - ratio) };
}

/** Keep a zoomed window inside the recorded domain. A window wider than the data snaps back to it. */
export function clampDomain(view: TimeDomain, full: TimeDomain): TimeDomain {
  const span = view.endMs - view.startMs;
  const fullSpan = full.endMs - full.startMs;
  if (span >= fullSpan || span <= 0) return full;
  let start = view.startMs;
  let end = view.endMs;
  if (start < full.startMs) {
    start = full.startMs;
    end = start + span;
  }
  if (end > full.endMs) {
    end = full.endMs;
    start = end - span;
  }
  return { startMs: start, endMs: end };
}

export function indexAt(x: number, width: number, count: number): number {
  if (count <= 0) return 0;
  if (width <= 0) return 0;
  const index = Math.floor((Math.min(width, Math.max(0, x)) / width) * count);
  return Math.max(0, Math.min(count - 1, index));
}

export const LEDGER_ROW_HEIGHT = 36;

/** The rows a viewport should mount. A non-finite scrollTop is the tail. */
export function visibleRange(
  scrollTop: number,
  viewport: number,
  count: number,
  rowHeight: number,
  overscan: number,
): { start: number; end: number } {
  if (count <= 0) return { start: 0, end: 0 };
  const windowRows = Math.max(1, Math.ceil(viewport / rowHeight));
  if (!Number.isFinite(scrollTop)) {
    const start = Math.max(0, count - windowRows - overscan);
    return { start, end: count };
  }
  const start = Math.max(0, Math.floor(scrollTop / rowHeight) - overscan);
  const end = Math.min(count, Math.ceil((scrollTop + viewport) / rowHeight) + overscan);
  return { start, end: Math.max(start, end) };
}

export function tailOffset(count: number, rowHeight: number, viewport: number): number {
  return Math.max(0, count * rowHeight - viewport);
}

/** Recorded milliseconds as a short duration. Negative or non-finite input is blank. */
export function formatDurationMs(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return '';
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const seconds = ms / 1000;
  if (seconds < 60) {
    const text = seconds < 10 ? seconds.toFixed(1) : seconds.toFixed(0);
    return `${text.endsWith('.0') ? text.slice(0, -2) : text}s`;
  }
  const minutes = Math.floor(seconds / 60);
  const rest = Math.round(seconds % 60);
  return `${minutes}m ${rest}s`;
}
