import { useMemo, useState, type ReactElement } from 'react';
import { useTranslation } from 'react-i18next';
import { asString, type RoostbotItem } from '@/lib/roostbot/frames';
import { latestRun, type TaskRun } from '../session/subagents/taskRuns';
import type { SubagentHistoryView } from '../session/subagents/historyStore';
import { Inspector } from './Inspector';
import { Ledger, type LedgerRow } from './Ledger';
import { TimeOverview } from './TimeOverview';
import {
  projectTrajectory,
  recordsInSelection,
  turnsOf,
  type NestedFacts,
  type OverviewSelection,
  type TrajectoryModel,
  type TrajectoryRecord,
} from './project';
import { useTrajectory } from './useTrajectory';

/**
 * The conversation's trajectory: a turn ledger, a time overview, and an
 * inspector. History comes from the thread's items; live rows come from the
 * event stream the chat is already reading.
 */
export function TrajectoryView({
  threadId,
  running = false,
  getSubagentHistory,
  getTaskRuns,
}: {
  threadId: string | null | undefined;
  running?: boolean;
  getSubagentHistory?: (id: string) => SubagentHistoryView | null;
  getTaskRuns?: (id: string) => readonly TaskRun[];
}): ReactElement {
  const { t } = useTranslation();
  const { items, turnUsage, phase, olderCursor, olderPhase, loadEarlier } = useTrajectory(threadId, running);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [selection, setSelection] = useState<OverviewSelection>(null);

  const nested = useMemo(
    () => collectNested(items, getSubagentHistory, getTaskRuns),
    [items, getSubagentHistory, getTaskRuns],
  );
  const model = useMemo(() => projectTrajectory(items, turnUsage, nested), [items, turnUsage, nested]);
  const visibleRecords = useMemo(() => recordsInSelection(model.records, selection), [model, selection]);
  const visibleTurns = useMemo(() => turnsOf(visibleRecords, model), [visibleRecords, model]);
  const rows = useMemo(() => flatten(visibleTurns), [visibleTurns]);
  const selected = model.records.find((record) => record.id === selectedId) ?? null;
  const selectedTurn = selected ? model.turns.find((turn) => turn.id === selected.turnId) ?? null : null;

  return (
    <div className="flex h-full min-h-0 flex-col lg:flex-row" data-testid="trajectory-view">
      <div className="flex min-h-0 min-w-0 flex-1 flex-col">
        {phase === 'error' && items.length === 0 ? (
          <p className="px-4 py-6 text-[13px]" style={{ color: 'var(--color-text-tertiary)' }}>{t('chat.trajectory.loadFailed')}</p>
        ) : phase === 'loading' && items.length === 0 ? (
          <p className="px-4 py-6 text-[13px]" style={{ color: 'var(--color-text-tertiary)' }}>{t('chat.trajectory.loading')}</p>
        ) : items.length === 0 ? (
          <p className="px-4 py-6 text-[13px]" style={{ color: 'var(--color-text-tertiary)' }}>{t('chat.trajectory.empty')}</p>
        ) : (
          <>
            <TimeOverview
              records={model.records}
              selectedId={selectedId}
              onSelect={setSelectedId}
              onSelection={setSelection}
            />
            {visibleRecords.length === 0 ? (
              <p className="px-4 py-6 text-[13px]" style={{ color: 'var(--color-text-tertiary)' }}>{t('chat.trajectory.overview.emptyRange')}</p>
            ) : (
              <Ledger
                rows={rows}
                selectedId={selectedId}
                onSelect={setSelectedId}
                older={olderCursor != null && selection === null}
                olderLoading={olderPhase === 'loading'}
                onLoadEarlier={loadEarlier}
              />
            )}
          </>
        )}
      </div>
      <Inspector record={selected} turn={selectedTurn} />
    </div>
  );
}

function flatten(turns: TrajectoryModel['turns']): LedgerRow[] {
  const rows: LedgerRow[] = [];
  for (const turn of turns) {
    rows.push({ kind: 'turn', key: `turn:${turn.id}`, index: turn.index, ...(turn.usage ? { usage: turn.usage } : {}) });
    for (const record of turn.records) rows.push({ kind: 'record', key: record.id, record });
  }
  return rows;
}

function collectNested(
  items: readonly RoostbotItem[],
  getSubagentHistory: ((id: string) => SubagentHistoryView | null) | undefined,
  getTaskRuns: ((id: string) => readonly TaskRun[]) | undefined,
): NestedFacts[] {
  if (!getSubagentHistory) return [];
  const facts: NestedFacts[] = [];
  for (const item of items) {
    if (item.type !== 'tool_call') continue;
    const callId = asString(item.call_id);
    if (!callId) continue;
    const history = getSubagentHistory(callId);
    if (!history) continue;
    const run = latestRun(getTaskRuns?.(history.agentId) ?? []);
    const startedAtMs = run?.startedAtMs ?? history.projectedRunStartedMs;
    const usage = history.tokenUsage;
    facts.push({
      callId,
      messages: history.messages,
      ...(usage && (usage.input > 0 || usage.output > 0) ? { tokenUsage: { input: usage.input, output: usage.output } } : {}),
      ...(typeof startedAtMs === 'number' ? { startedAtMs } : {}),
      ...(typeof run?.finishedAtMs === 'number' ? { finishedAtMs: run.finishedAtMs } : {}),
    });
  }
  return facts;
}

export type { TrajectoryRecord };
