/**
 * `ashare.health` — whether the market data under this board is actually
 * arriving: the provider chain's state, its breaker, and the push connection.
 *
 * Reads the existing `/market-data/status` endpoint, which reports what this
 * instance observed rather than probing upstream (docs/contracts/market-data.md
 * §6). Deliberately not gated on the `market` feature: an unconfigured upstream
 * is reported as `configured: false`, and hiding the widget would hide the one
 * answer a reader needs when the board is empty.
 *
 * @module pages/Dashboard/widgets/definitions/AshareHealthWidget
 */
import { useTranslation } from 'react-i18next';
import type { TFunction } from 'i18next';
import { Activity, RotateCw } from 'lucide-react';
import { relativeTime } from '@/lib/format';
import { useLocale } from '@/hooks/useLocale';
import { useNow } from '@/hooks/useNow';
import { useMarketDataWSContext } from '@/pages/MarketView/contexts/MarketDataWSContext';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';
import { useAshareHealth } from '../../hooks/useAshareDashboard';
import type { AshareHealth, AshareHealthSource } from '../../utils/ashare';
import { AshareAsOf, AshareStatePanel, ashareViewState } from './_asharePrimitives';

type HealthConfig = Record<string, never>;

/** The lexicons live in the catalog, not here (both locales ship). */
const UPSTREAM_LABEL_KEY: Record<string, string> = {
  ok: 'dashboard.widgets.ashareHealth.upstreamOk',
  degraded: 'dashboard.widgets.ashareHealth.upstreamDegraded',
  down: 'dashboard.widgets.ashareHealth.upstreamDown',
};

const UPSTREAM_TONE: Record<string, string> = {
  ok: 'var(--color-profit)',
  degraded: 'var(--color-warning)',
  down: 'var(--color-loss)',
};

const WS_LABEL_KEY: Record<string, string> = {
  connected: 'dashboard.widgets.ashareHealth.wsConnected',
  connecting: 'dashboard.widgets.ashareHealth.wsConnecting',
  reconnecting: 'dashboard.widgets.ashareHealth.wsReconnecting',
  disconnected: 'dashboard.widgets.ashareHealth.wsDisconnected',
  disabled: 'dashboard.widgets.ashareHealth.wsDisabled',
};

function upstreamLabel(state: string, t: TFunction): string {
  const key = UPSTREAM_LABEL_KEY[state];
  return key ? t(key) : state;
}

function Scoreboard({
  label,
  value,
  tone,
}: {
  label: string;
  value: string;
  tone?: string;
}) {
  return (
    <div className="flex flex-col gap-0.5 min-w-0">
      <span className="text-[0.5938rem] uppercase tracking-[0.14em]" style={{ color: 'var(--color-text-tertiary)' }}>
        {label}
      </span>
      <span
        className="dashboard-mono text-[0.6875rem] truncate tabular-nums"
        style={{ color: tone ?? 'var(--color-text-primary)' }}
      >
        {value}
      </span>
    </div>
  );
}

export interface AshareHealthViewProps {
  health: AshareHealth | null;
  /** The market WebSocket's state, as its provider names it. */
  wsStatus: string;
  loading: boolean;
  error: Error | null;
  stale: boolean;
  /** RFC 3339 from the endpoint: the moment this instance took the reading. */
  asOf: string | null;
  refetch: () => void;
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function AshareHealthView({
  health,
  wsStatus,
  loading,
  error,
  stale,
  asOf,
  refetch,
}: AshareHealthViewProps) {
  const { t } = useTranslation();
  const locale = useLocale();
  const now = useNow();
  const configured = health?.configured === true;
  const state = ashareViewState({
    loading,
    error,
    count: configured ? 1 : 0,
  });

  if (state !== 'ready') {
    return (
      <div className="h-full">
        <AshareStatePanel
          state={state}
          onRetry={refetch}
          emptyIcon={<Activity className="h-4 w-4" style={{ color: 'var(--color-text-tertiary)' }} />}
          emptyTitle={t('dashboard.widgets.ashareHealth.notConfigured')}
          emptyHint={t('dashboard.widgets.ashareHealth.notConfiguredHint')}
        />
      </div>
    );
  }

  const upstream = health?.upstream ?? 'down';
  const sources = health?.sources ?? [];
  const wsLabelKey = WS_LABEL_KEY[wsStatus];

  return (
    <div className="flex h-full flex-col justify-between gap-2" data-testid="ashare-health">
      <div className="flex flex-wrap gap-x-6 gap-y-2">
        <Scoreboard
          label={t('dashboard.widgets.ashareHealth.upstream')}
          value={upstreamLabel(upstream, t)}
          tone={UPSTREAM_TONE[upstream] ?? 'var(--color-text-primary)'}
        />
        <Scoreboard
          label={t('dashboard.widgets.ashareHealth.consecutiveFailures')}
          value={String(health?.consecutiveFailures ?? 0)}
          tone={health && health.consecutiveFailures > 0 ? 'var(--color-warning)' : undefined}
        />
        {health?.lastSuccessAt ? (
          <Scoreboard
            label={t('dashboard.widgets.ashareHealth.lastSuccess')}
            value={relativeTime(health.lastSuccessAt, locale, now)}
          />
        ) : null}
        {health?.cooldownUntil ? (
          <Scoreboard
            label={t('dashboard.widgets.ashareHealth.cooldownUntil')}
            value={relativeTime(health.cooldownUntil, locale, now)}
            tone="var(--color-warning)"
          />
        ) : null}
        <Scoreboard
          label={t('dashboard.widgets.ashareHealth.push')}
          value={wsLabelKey ? t(wsLabelKey) : wsStatus}
        />
      </div>

      {health?.lastError ? (
        <p
          className="truncate text-[0.625rem]"
          style={{ color: 'var(--color-text-tertiary)' }}
          title={health.lastError}
        >
          {t('dashboard.widgets.ashareHealth.lastError', { message: health.lastError })}
        </p>
      ) : null}

      {sources.length > 0 ? (
        <div className="flex flex-wrap gap-x-4 gap-y-1">
          {sources.map((source: AshareHealthSource) => (
            <span key={source.source} className="inline-flex items-baseline gap-1">
              <span className="dashboard-mono text-[0.625rem]" style={{ color: 'var(--color-text-secondary)' }}>
                {source.source}
              </span>
              <span
                className="text-[0.625rem] uppercase tracking-[0.1em]"
                style={{ color: UPSTREAM_TONE[source.state] ?? 'var(--color-text-tertiary)' }}
              >
                {upstreamLabel(source.state, t)}
              </span>
              {source.consecutiveFailures > 0 ? (
                <span className="dashboard-mono text-[0.625rem]" style={{ color: 'var(--color-text-tertiary)' }}>
                  ×{source.consecutiveFailures}
                </span>
              ) : null}
            </span>
          ))}
        </div>
      ) : null}

      <div className="flex items-center justify-between gap-2">
        <AshareAsOf asOf={asOf} stale={stale} />
        <button
          type="button"
          onClick={refetch}
          className="dash-link flex items-center gap-1 text-[0.625rem] widget-drag-cancel"
          aria-label={t('dashboard.widgets.ashareShared.retry')}
        >
          <RotateCw className="h-3 w-3" />
        </button>
      </div>
    </div>
  );
}

function AshareHealthWidget(_props: WidgetRenderProps<HealthConfig>) {
  const health = useAshareHealth();
  const { connectionStatus } = useMarketDataWSContext();
  return <AshareHealthView {...health} wsStatus={connectionStatus} />;
}

registerWidget<HealthConfig>({
  type: 'ashare.health',
  titleKey: 'dashboard.widgets.ashareHealth.title',
  descriptionKey: 'dashboard.widgets.ashareHealth.description',
  category: 'markets',
  icon: Activity,
  component: AshareHealthWidget,
  defaultConfig: {},
  defaultSize: { w: 12, h: 7 },
  minSize: { w: 4, h: 5 },
  maxSize: { w: 12, h: 12 },
  singleton: true,
});

export default AshareHealthWidget;
