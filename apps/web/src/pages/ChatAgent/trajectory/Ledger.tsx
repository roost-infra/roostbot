import { useEffect, useLayoutEffect, useRef, useState, type ReactElement } from 'react';
import { useTranslation } from 'react-i18next';
import type { TurnUsage } from './source';
import type { TrajectoryRecord } from './project';
import { LEDGER_ROW_HEIGHT, tailOffset, visibleRange } from './overview';
import { kindLabel, statusLabel } from './labels';

const OVERSCAN = 8;

export type LedgerRow =
  | { kind: 'turn'; key: string; index: number; usage?: TurnUsage }
  | { kind: 'record'; key: string; record: TrajectoryRecord };

/**
 * The turn ledger. Long threads open on the tail and only mount the rows
 * inside the viewport. Scrolling up stops the view from chasing new rows.
 */
export function Ledger({
  rows,
  selectedId,
  onSelect,
  older,
  olderLoading,
  onLoadEarlier,
}: {
  rows: readonly LedgerRow[];
  selectedId: string | null;
  onSelect: (id: string) => void;
  older: boolean;
  olderLoading: boolean;
  onLoadEarlier: () => void;
}): ReactElement {
  const { t } = useTranslation();
  const scroller = useRef<HTMLDivElement>(null);
  const follow = useRef(true);
  const [scrollTop, setScrollTop] = useState(Number.POSITIVE_INFINITY);
  const [viewport, setViewport] = useState(480);
  const prevLen = useRef(0);
  const prevFirst = useRef<string | undefined>(undefined);

  useEffect(() => {
    const el = scroller.current;
    if (!el || typeof ResizeObserver === 'undefined') return;
    const observer = new ResizeObserver(() => setViewport(el.clientHeight || 480));
    observer.observe(el);
    setViewport(el.clientHeight || 480);
    return () => observer.disconnect();
  }, []);

  useLayoutEffect(() => {
    const el = scroller.current;
    if (!el) return;
    const added = rows.length - prevLen.current;
    const prepended = added > 0 && rows[0]?.key !== prevFirst.current && prevLen.current > 0;
    prevLen.current = rows.length;
    prevFirst.current = rows[0]?.key;
    if (follow.current) {
      el.scrollTop = tailOffset(rows.length, LEDGER_ROW_HEIGHT, el.clientHeight || viewport);
      return;
    }
    if (prepended) el.scrollTop += added * LEDGER_ROW_HEIGHT;
  }, [rows, viewport]);

  useEffect(() => {
    if (!selectedId) return;
    const index = rows.findIndex((row) => row.kind === 'record' && row.record.id === selectedId);
    const el = scroller.current;
    if (index < 0 || !el) return;
    const top = index * LEDGER_ROW_HEIGHT;
    const view = el.clientHeight || viewport;
    if (top < el.scrollTop || top + LEDGER_ROW_HEIGHT > el.scrollTop + view) {
      follow.current = false;
      el.scrollTop = Math.max(0, top - LEDGER_ROW_HEIGHT);
      setScrollTop(el.scrollTop);
    }
  }, [selectedId, rows, viewport]);

  const range = visibleRange(scrollTop, viewport, rows.length, LEDGER_ROW_HEIGHT, OVERSCAN);
  const slice = rows.slice(range.start, range.end);

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      {older && (
        <button
          type="button"
          className="shrink-0 px-4 py-2 text-left text-[13px]"
          style={{ color: 'var(--color-text-secondary)' }}
          onClick={onLoadEarlier}
          disabled={olderLoading}
        >
          {olderLoading ? t('chat.trajectory.loadingEarlier') : t('chat.trajectory.loadEarlier')}
        </button>
      )}
      <div
        ref={scroller}
        className="min-h-0 flex-1 overflow-auto"
        onScroll={(event) => {
          const el = event.currentTarget;
          const distance = el.scrollHeight - el.scrollTop - el.clientHeight;
          follow.current = distance < LEDGER_ROW_HEIGHT * 2;
          setScrollTop(el.scrollTop);
        }}
      >
        <div
          role="listbox"
          aria-label={t('chat.trajectory.ledger')}
          className="relative"
          style={{ height: rows.length * LEDGER_ROW_HEIGHT }}
        >
          {slice.map((row, offset) => {
            const index = range.start + offset;
            const top = index * LEDGER_ROW_HEIGHT;
            if (row.kind === 'turn') {
              return (
                <div
                  key={row.key}
                  className="absolute inset-x-0 flex items-center border-t px-4 text-[12px] font-medium"
                  style={{ top, height: LEDGER_ROW_HEIGHT, borderColor: 'var(--color-border-muted)', color: 'var(--color-text-secondary)' }}
                >
                  {t('chat.trajectory.turn', { index: row.index })}
                </div>
              );
            }
            const record = row.record;
            const selected = record.id === selectedId;
            const label = record.kind === 'tool' || record.kind === 'command' || record.kind === 'artifact'
              ? record.title
              : kindLabel(t, record.kind);
            return (
              <button
                key={row.key}
                type="button"
                role="option"
                aria-selected={selected}
                data-record-id={record.id}
                data-in-progress={record.inProgress ? '' : undefined}
                data-duration={record.durationMs}
                className="absolute inset-x-0 flex items-center gap-3 px-4 text-left text-[13px]"
                style={{
                  top,
                  height: LEDGER_ROW_HEIGHT,
                  paddingLeft: 16 + record.depth * 16,
                  background: selected ? 'var(--color-accent-soft)' : 'transparent',
                  color: 'var(--color-text-primary)',
                }}
                onClick={() => onSelect(record.id)}
              >
                <span className="w-8 shrink-0 tabular-nums" style={{ color: 'var(--color-text-tertiary)' }}>{record.index + 1}</span>
                <span className="w-28 shrink-0 truncate" style={{ color: 'var(--color-text-secondary)' }}>{label}</span>
                <span className="min-w-0 flex-1 truncate">{record.preview}</span>
                <span className="w-24 shrink-0 truncate text-right" style={{ color: 'var(--color-text-tertiary)' }}>
                  {record.inProgress ? (
                    <span data-start-marker="">{t('chat.trajectory.running')}</span>
                  ) : (
                    statusLabel(t, record.status, false)
                  )}
                </span>
              </button>
            );
          })}
        </div>
      </div>
    </div>
  );
}
