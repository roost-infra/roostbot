import { useEffect, useMemo, useRef, useState, type ReactElement } from 'react';
import { useTranslation } from 'react-i18next';
import { formatTimestamp } from '@/lib/format';
import { useLocale } from '@/hooks/useLocale';
import type { TrajectoryRecord } from './project';
import type { OverviewSelection } from './project';
import {
  clampDomain,
  domainOf,
  formatDurationMs,
  indexAt,
  marksOf,
  msAt,
  xOf,
  zoomDomain,
  type OverviewMark,
  type TimeDomain,
} from './overview';

const HOVER_MS = 500;

/**
 * Recorded starts and durations, left to right.
 *
 * When nothing has a clock, the strip is record order: equal slots, no
 * durations, and the caption says the times were not recorded. Wheel zoom
 * and right-drag pan apply only to a real time domain.
 */
export function TimeOverview({
  records,
  selectedId,
  onSelect,
  onSelection,
}: {
  records: readonly TrajectoryRecord[];
  selectedId: string | null;
  onSelect: (id: string) => void;
  onSelection: (selection: OverviewSelection) => void;
}): ReactElement {
  const { t } = useTranslation();
  const locale = useLocale();
  const marks = useMemo(() => marksOf(records), [records]);
  const full = useMemo(() => domainOf(marks), [marks]);
  // null = the whole recorded domain. A zoom or pan stores the window the
  // pointer asked for; it is clamped back into the data when that domain moves.
  const [manual, setManual] = useState<TimeDomain | null>(null);
  const view = full && manual ? clampDomain(manual, full) : full;
  const track = useRef<HTMLDivElement>(null);
  const [trackWidth, setTrackWidth] = useState(0);
  const widthRef = useRef(0);
  const [tip, setTip] = useState<{ mark: OverviewMark; x: number; y: number } | null>(null);
  const hoverTimer = useRef<number | null>(null);
  const drag = useRef<{ x: number; pointer: number; moved: boolean; button: number; domain: TimeDomain | null } | null>(null);
  const [draft, setDraft] = useState<{ x0: number; x1: number } | null>(null);

  useEffect(() => {
    const el = track.current;
    if (!el || typeof ResizeObserver === 'undefined') return;
    const measure = () => {
      widthRef.current = el.clientWidth;
      setTrackWidth(el.clientWidth);
    };
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    measure();
    return () => observer.disconnect();
  }, []);

  const timed = full !== null && view !== null;
  const untimed = marks.reduce((count, mark) => count + (mark.startMs === undefined ? 1 : 0), 0);

  const clearHover = () => {
    if (hoverTimer.current !== null) window.clearTimeout(hoverTimer.current);
    hoverTimer.current = null;
    setTip(null);
  };

  const localX = (clientX: number): number => {
    const rect = track.current?.getBoundingClientRect();
    if (!rect) return 0;
    return clientX - rect.left;
  };

  const width = () => widthRef.current;

  return (
    <section aria-label={t('chat.trajectory.overview.label')} className="shrink-0 border-b px-4 py-2" style={{ borderColor: 'var(--color-border-muted)' }}>
      <div className="mb-1 flex items-baseline justify-between gap-3">
        <h2 className="text-[12px] font-medium" style={{ color: 'var(--color-text-secondary)' }}>{t('chat.trajectory.overview.label')}</h2>
        <p className="truncate text-[12px]" style={{ color: 'var(--color-text-tertiary)' }}>
          {timed
            ? (untimed > 0 ? t('chat.trajectory.overview.untimed', { count: untimed }) : '')
            : t('chat.trajectory.overview.noTimes')}
        </p>
      </div>
      <div
        ref={track}
        className="relative h-12 rounded-md"
        style={{ background: 'var(--color-bg-canvas)' }}
        onContextMenu={(event) => {
          event.preventDefault();
          onSelection(null);
          setDraft(null);
        }}
        onWheel={(event) => {
          if (!timed || !full || !view) return;
          event.preventDefault();
          const ratio = width() === 0 ? 0.5 : localX(event.clientX) / width();
          const factor = event.deltaY > 0 ? 1.15 : 1 / 1.15;
          setManual(clampDomain(zoomDomain(view, factor, ratio), full));
        }}
        onPointerDown={(event) => {
          const domain = view;
          const zoomed = !!full && !!domain && domain.endMs - domain.startMs < full.endMs - full.startMs - 0.5;
          if (event.button === 2 && !zoomed) return;
          drag.current = { x: localX(event.clientX), pointer: event.pointerId, moved: false, button: event.button, domain };
          event.currentTarget.setPointerCapture(event.pointerId);
        }}
        onPointerMove={(event) => {
          const current = drag.current;
          if (!current) return;
          const x = localX(event.clientX);
          if (Math.abs(x - current.x) > 4) current.moved = true;
          if (!current.moved) return;
          if (current.button === 2 && current.domain && full) {
            const span = current.domain.endMs - current.domain.startMs;
            const delta = width() === 0 ? 0 : -((x - current.x) / width()) * span;
            setManual(clampDomain({
              startMs: current.domain.startMs + delta,
              endMs: current.domain.endMs + delta,
            }, full));
            return;
          }
          if (current.button === 0) setDraft({ x0: current.x, x1: x });
        }}
        onPointerUp={(event) => {
          const current = drag.current;
          drag.current = null;
          if (!current) return;
          const x = localX(event.clientX);
          if (current.button === 2) return;
          if (!current.moved) {
            setDraft(null);
            const hit = markAt(marks, x, width(), timed ? view : null);
            if (hit) onSelect(hit.recordId);
            return;
          }
          setDraft(null);
          if (!timed) {
            const from = indexAt(Math.min(current.x, x), width(), marks.length);
            const to = indexAt(Math.max(current.x, x), width(), marks.length);
            onSelection({ kind: 'order', from, to });
            return;
          }
          if (!view) return;
          const startMs = msAt(Math.min(current.x, x), view, width());
          const endMs = msAt(Math.max(current.x, x), view, width());
          onSelection({ kind: 'time', startMs, endMs });
        }}
      >
        {timed && view && marks.map((mark) => {
          if (mark.startMs === undefined) return null;
          const left = xOf(mark.startMs, view, trackWidth || 1);
          const right = mark.endMs !== undefined ? xOf(mark.endMs, view, trackWidth || 1) : left;
          const bar = Math.max(2, right - left);
          const selected = mark.recordId === selectedId;
          return (
            <button
              key={mark.recordId}
              type="button"
              title={mark.label}
              data-overview-id={mark.recordId}
              data-point={mark.endMs === undefined ? '' : undefined}
              className="absolute top-2 h-8 rounded-sm"
              style={{
                left,
                width: bar,
                background: selected ? 'var(--color-accent)' : 'var(--color-border-strong, var(--color-border-muted))',
                opacity: selected ? 1 : 0.85,
              }}
              onPointerEnter={(event) => {
                clearHover();
                const next = mark;
                hoverTimer.current = window.setTimeout(() => {
                  setTip({ mark: next, x: event.clientX, y: event.clientY });
                }, HOVER_MS);
              }}
              onPointerLeave={clearHover}
            />
          );
        })}
        {!timed && marks.map((mark, index) => {
          const slot = marks.length === 0 ? 0 : 100 / marks.length;
          const selected = mark.recordId === selectedId;
          return (
            <button
              key={mark.recordId}
              type="button"
              data-overview-id={mark.recordId}
              data-point=""
              className="absolute top-2 h-8 rounded-sm"
              style={{
                left: `${index * slot}%`,
                width: `max(2px, calc(${slot}% - 2px))`,
                background: selected ? 'var(--color-accent)' : 'var(--color-border-muted)',
              }}
              onPointerEnter={(event) => {
                clearHover();
                const next = mark;
                hoverTimer.current = window.setTimeout(() => {
                  setTip({ mark: next, x: event.clientX, y: event.clientY });
                }, HOVER_MS);
              }}
              onPointerLeave={clearHover}
            />
          );
        })}
        {draft && (
          <div
            className="pointer-events-none absolute top-1 h-10 rounded-sm"
            style={{
              left: Math.min(draft.x0, draft.x1),
              width: Math.abs(draft.x1 - draft.x0),
              background: 'var(--color-accent-soft)',
            }}
          />
        )}
      </div>
      {tip && (
        <p
          role="tooltip"
          className="pointer-events-none fixed z-20 rounded-md px-2 py-1 text-[12px] shadow-sm"
          style={{ left: tip.x + 8, top: tip.y + 12, background: 'var(--color-bg-elevated)', color: 'var(--color-text-primary)' }}
        >
          {tip.mark.startMs === undefined
            ? t('chat.trajectory.overview.hoverNoTime')
            : [
              formatTimestamp(new Date(tip.mark.startMs).toISOString(), locale),
              tip.mark.endMs !== undefined ? formatDurationMs(tip.mark.endMs - tip.mark.startMs) : '',
            ].filter(Boolean).join(' · ')}
        </p>
      )}
    </section>
  );
}

function markAt(marks: readonly OverviewMark[], x: number, width: number, domain: TimeDomain | null): OverviewMark | undefined {
  if (marks.length === 0 || width <= 0) return undefined;
  if (!domain) return marks[indexAt(x, width, marks.length)];
  let best: OverviewMark | undefined;
  let bestDistance = Number.POSITIVE_INFINITY;
  for (const mark of marks) {
    if (mark.startMs === undefined) continue;
    const left = xOf(mark.startMs, domain, width);
    const right = mark.endMs !== undefined ? xOf(mark.endMs, domain, width) : left + 2;
    if (x >= left && x <= Math.max(left + 2, right)) return mark;
    const distance = Math.min(Math.abs(x - left), Math.abs(x - right));
    if (distance < bestDistance) {
      best = mark;
      bestDistance = distance;
    }
  }
  return bestDistance <= 8 ? best : undefined;
}
