/**
 * `ashare.agentDesk` — the agent's side of the board: what is open, what is
 * running, what is waiting on a decision.
 *
 * Both lists already exist on the dashboard as widgets of their own; this one
 * is the compact desk the A-share preset puts beside the tape, so a reader can
 * see the market and the agents working it on one screen. The reads are the
 * existing threads and automations endpoints — no new contract.
 *
 * @module pages/Dashboard/widgets/definitions/AshareAgentDeskWidget
 */
import { useTranslation } from 'react-i18next';
import { useNavigate } from 'react-router';
import { ArrowUpRight, LayoutDashboard } from 'lucide-react';
import { relativeTime, shortMonthDay } from '@/lib/format';
import { useLocale } from '@/hooks/useLocale';
import { useNow } from '@/hooks/useNow';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useAshareAgentDesk } from '../../hooks/useAshareDashboard';
import type { AshareDeskCensus, AshareDeskThread } from '../../hooks/useAshareDashboard';
import { AshareAsOf, AshareStatePanel, ashareViewState } from './_asharePrimitives';

type AgentDeskConfig = Record<string, never>;

const MAX_THREAD_ROWS = 5;

export interface AshareAgentDeskViewProps {
  threads: AshareDeskThread[];
  census: AshareDeskCensus;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
}

/** One thread row: its name, and how long ago it moved. */
function ThreadRow({ thread }: { thread: AshareDeskThread }) {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const locale = useLocale();
  const now = useNow();
  const when = thread.updatedAt ? relativeTime(thread.updatedAt, locale, now) : '';
  return (
    <button
      type="button"
      onClick={() => navigate(`/chat/t/${encodeURIComponent(thread.id)}`)}
      className="group flex w-full items-baseline gap-2 rounded-md py-1 pr-1 pl-2 text-left transition-colors hover:bg-[var(--color-bg-hover)] widget-drag-cancel"
    >
      <span
        className="min-w-0 flex-1 truncate text-[0.6875rem]"
        style={{ color: 'var(--color-text-primary)' }}
        title={thread.title || t('dashboard.widgets.ashareAgentDesk.untitled')}
      >
        {thread.title || t('dashboard.widgets.ashareAgentDesk.untitled')}
      </span>
      <span
        className="shrink-0 dashboard-mono text-[0.625rem] tabular-nums"
        style={{ color: 'var(--color-text-tertiary)' }}
      >
        {when}
      </span>
    </button>
  );
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareAgentDeskView({
  threads,
  census,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareAgentDeskViewProps) {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const count = threads.length + census.total;
  const state = ashareViewState({ loading, error, count });

  if (state !== 'ready') {
    return (
      <div className="h-full">
        <AshareStatePanel
          state={state}
          onRetry={refetch}
          emptyIcon={<LayoutDashboard className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareAgentDesk.empty')}
          emptyHint={t('dashboard.widgets.ashareAgentDesk.emptyHint')}
        />
      </div>
    );
  }

  const censusRows: Array<{ label: string; value: number }> = [
    { label: t('dashboard.widgets.ashareAgentDesk.censusAttention'), value: census.attention },
    { label: t('dashboard.widgets.ashareAgentDesk.censusRunning'), value: census.running },
    { label: t('dashboard.widgets.ashareAgentDesk.censusScheduled'), value: census.scheduled },
  ].filter((row) => row.value > 0);

  return (
    <div className="flex h-full flex-col gap-2" data-testid="ashare-agent-desk">
      {threads.length > 0 ? (
        <section className="min-h-0 flex-1">
          <div className="flex items-baseline gap-2 pb-0.5">
            <span
              className="text-[0.5938rem] font-semibold uppercase tracking-[0.16em]"
              style={{ color: 'var(--color-text-tertiary)' }}
            >
              {t('dashboard.widgets.ashareAgentDesk.threadsLabel')}
            </span>
            <span className="flex-1 h-px" style={{ backgroundColor: 'var(--color-border-muted)' }} />
            <span
              className="dashboard-mono tabular-nums text-[0.625rem]"
              style={{ color: 'var(--color-text-tertiary)' }}
            >
              {String(threads.length).padStart(2, '0')}
            </span>
          </div>
          <div className="flex flex-col overflow-y-auto">
            {threads.slice(0, MAX_THREAD_ROWS).map((thread) => (
              <ThreadRow key={thread.id} thread={thread} />
            ))}
          </div>
        </section>
      ) : null}

      {census.total > 0 ? (
        <section>
          <div className="flex items-baseline gap-2 pb-1">
            <span
              className="text-[0.5938rem] font-semibold uppercase tracking-[0.16em]"
              style={{ color: 'var(--color-text-tertiary)' }}
            >
              {t('dashboard.widgets.ashareAgentDesk.automationsLabel')}
            </span>
            <span className="flex-1 h-px" style={{ backgroundColor: 'var(--color-border-muted)' }} />
            <button
              type="button"
              onClick={() => navigate('/automations')}
              className="dash-link flex items-center gap-0.5 text-[0.625rem] widget-drag-cancel"
            >
              {t('dashboard.widgets.ashareAgentDesk.viewAutomations')}
              <ArrowUpRight className="h-2.5 w-2.5" />
            </button>
          </div>
          <div className="flex flex-wrap gap-x-3 gap-y-1">
            {censusRows.map((row) => (
              <span key={row.label} className="inline-flex items-baseline gap-1">
                <span
                  className="dashboard-mono tabular-nums text-[0.6875rem]"
                  style={{ color: 'var(--color-text-primary)' }}
                >
                  {row.value}
                </span>
                <span className="text-[0.625rem]" style={{ color: 'var(--color-text-tertiary)' }}>
                  {row.label}
                </span>
              </span>
            ))}
          </div>
        </section>
      ) : null}

      <AshareAsOf asOf={asOf} stale={stale} />
    </div>
  );
}

function AshareAgentDeskWidget(_props: WidgetRenderProps<AgentDeskConfig>) {
  const desk = useAshareAgentDesk();
  return <AshareAgentDeskView {...desk} />;
}

registerWidget<AgentDeskConfig>({
  type: 'ashare.agentDesk',
  titleKey: 'dashboard.widgets.ashareAgentDesk.title',
  descriptionKey: 'dashboard.widgets.ashareAgentDesk.description',
  category: 'agent',
  icon: LayoutDashboard,
  component: AshareAgentDeskWidget,
  defaultConfig: {},
  defaultSize: { w: 5, h: 20 },
  minSize: { w: 3, h: 12 },
  maxSize: { w: 12, h: 30 },
});

export default AshareAgentDeskWidget;
