/**
 * `ashare.watchlistBoard` — the reader's own watchlist as the A-share board's
 * centrepiece.
 *
 * Rows come from the dashboard's watchlist (membership + the shared quote
 * layer, which the market WebSocket writes through), so this board and the
 * generic watchlist widget price the same symbol from one cache entry. What it
 * adds is the A-share reading of the four states: an unpriced board still lists
 * its symbols, and the print time is always on screen.
 *
 * @module pages/Dashboard/widgets/definitions/AshareWatchlistBoardWidget
 */
import { useTranslation } from 'react-i18next';
import { Eye } from 'lucide-react';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { FeatureOff } from '@/components/FeatureOff';
import type { MarketStatusData } from '@/lib/marketUtils';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useDashboardContext } from '../framework/DashboardDataContext';
import { useAshareWatchlistBoard } from '../../hooks/useAshareDashboard';
import type { WatchlistRow } from '../../hooks/useWatchlistData';
import {
  HoldingsAddButton,
  WatchlistRowItem,
  WatchlistTable,
} from './_holdingsPrimitives';
import { AshareAsOf, AshareStatePanel, ashareViewState } from './_asharePrimitives';

type WatchlistBoardConfig = Record<string, never>;

export interface AshareWatchlistBoardViewProps {
  rows: WatchlistRow[];
  marketStatus: MarketStatusData | null;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  asOf: number | null;
  refetch: () => void;
  onAdd: () => void;
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareWatchlistBoardView({
  rows,
  marketStatus,
  loading,
  error,
  stale,
  asOf,
  refetch,
  onAdd,
}: AshareWatchlistBoardViewProps) {
  const { t } = useTranslation();
  const state = ashareViewState({ loading, error, count: rows.length });

  if (state !== 'ready') {
    return (
      <div className="h-full">
        <AshareStatePanel
          state={state}
          onRetry={refetch}
          emptyIcon={<Eye className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareWatchlistBoard.empty')}
          emptyHint={t('dashboard.widgets.ashareWatchlistBoard.emptyHint')}
          emptyAction={
            <button
              type="button"
              onClick={onAdd}
              className="dash-link text-[0.6875rem] uppercase tracking-wider widget-drag-cancel"
            >
              {t('dashboard.widgets.ashareWatchlistBoard.emptyCta')}
            </button>
          }
        />
      </div>
    );
  }

  return (
    <div className="widget-term dash-fill" data-testid="ashare-watchlist-board">
      <div className="flex items-center justify-between gap-2 pb-1">
        <span className="dashboard-mono text-[0.6875rem]" style={{ color: 'var(--color-text-tertiary)' }}>
          {rows.length}
        </span>
        <AshareAsOf asOf={asOf} stale={stale} />
      </div>
      <div className="dash-scroll">
        <WatchlistTable>
          {rows.map((row) => (
            <WatchlistRowItem
              key={row.watchlist_item_id ?? row.symbol}
              item={row}
              marketStatus={marketStatus}
            />
          ))}
        </WatchlistTable>
        <HoldingsAddButton
          label={t('dashboard.widgets.ashareWatchlistBoard.addSymbol')}
          onClick={onAdd}
        />
      </div>
    </div>
  );
}

function AshareWatchlistBoardWidget(_props: WidgetRenderProps<WatchlistBoardConfig>) {
  const { t } = useTranslation();
  const marketEnabled = useFeatureEnabled('market');
  const { dashboard, watchlistHandlers } = useDashboardContext();
  const board = useAshareWatchlistBoard();

  if (!marketEnabled) {
    return <FeatureOff hint={t('dashboard.widgets.ashareWatchlistBoard.notEnabled')} />;
  }
  return (
    <AshareWatchlistBoardView
      rows={board.rows}
      marketStatus={dashboard.marketStatus}
      loading={board.loading}
      error={board.error}
      stale={board.stale}
      asOf={board.asOf}
      refetch={board.refetch}
      onAdd={watchlistHandlers.onAdd}
    />
  );
}

registerWidget<WatchlistBoardConfig>({
  type: 'ashare.watchlistBoard',
  titleKey: 'dashboard.widgets.ashareWatchlistBoard.title',
  descriptionKey: 'dashboard.widgets.ashareWatchlistBoard.description',
  category: 'personal',
  icon: Eye,
  component: AshareWatchlistBoardWidget,
  defaultConfig: {},
  defaultSize: { w: 7, h: 20 },
  minSize: { w: 3, h: 10 },
  maxSize: { w: 12, h: 30 },
  fitToContent: true,
});

export default AshareWatchlistBoardWidget;
