/**
 * `knowledge.relatedStock`: the vault's notes about the reader's own symbols.
 *
 * The other half of the vault pair: `knowledge.recent` answers "what did the
 * agent write last", this one answers "what does it know about what I hold".
 * A symbol comes from the watchlist or a portfolio holding; the note's own
 * frontmatter says which symbols it is about (ADR 0020 §2, P0 only reads
 * `reason: frontmatter`).
 *
 * `/knowledge/related` answers one selector at a time, so the board reads the
 * first few of the reader's symbols and merges the answers (newest first). The
 * cap keeps a long watchlist from turning a glance into a file scan.
 *
 * @module pages/Dashboard/widgets/definitions/KnowledgeRelatedStockWidget
 */
import { useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import { useNavigate } from 'react-router';
import { useQueries } from '@tanstack/react-query';
import { LibraryBig, Link2 } from 'lucide-react';

import { queryKeys } from '@/lib/queryKeys';
import { relativeTime } from '@/lib/format';
import { useLocale } from '@/hooks/useLocale';
import { useNow } from '@/hooks/useNow';
import { relatedVaultNotes } from '@/pages/Knowledge/utils/api';
import {
  mergeRelatedNotes,
  summarizeRelatedQueries,
  type RelatedGroup,
  type RelatedNote,
} from '@/pages/Knowledge/utils/related';
import { useDashboardContext } from '../framework/DashboardDataContext';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';

type RelatedStockConfig = { limit?: number };

/**
 * How many of the reader's symbols the board asks about. Each answer scans the
 * vault's files, so a long watchlist would make the card expensive; the newest
 * related notes are what the glance is for, not completeness.
 */
export const RELATED_SYMBOL_LIMIT = 8;

export interface KnowledgeRelatedStockViewProps {
  notes: readonly RelatedNote[];
  loading: boolean;
  error: Error | null;
  /** Some symbols failed while others were read; keep the rows and offer retry. */
  partialError?: boolean;
  hasSymbols: boolean;
  refetch: () => void;
}

/** The pure body, rendered from a hook's props so a test can state it directly. */
export function KnowledgeRelatedStockView({
  notes,
  loading,
  error,
  partialError = false,
  hasSymbols,
  refetch,
}: KnowledgeRelatedStockViewProps) {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const locale = useLocale();
  const now = useNow();

  return (
    <div className="flex h-full min-h-0 flex-col" data-testid="knowledge-related-stock">
      <div className="flex flex-shrink-0 items-center gap-2 px-3 pt-2.5 pb-1.5">
        <Link2 size={14} style={{ color: 'var(--color-accent-primary)' }} />
        <span className="text-xs font-medium">{t('dashboard.widgets.knowledgeRelatedStock.title')}</span>
        <button
          type="button"
          onClick={() => navigate('/knowledge')}
          className="ml-auto rounded px-1 text-[11px] clips-focus-ring tap-target"
          style={{ color: 'var(--color-text-tertiary)' }}
        >
          {t('dashboard.widgets.knowledgeRelatedStock.all')}
        </button>
      </div>

      <div className="min-h-0 flex-1 overflow-auto">
        {loading ? (
          <p className="px-3 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>
            {t('dashboard.widgets.knowledgeRelatedStock.loading')}
          </p>
        ) : (
          <>
            {error ? (
              <p
                className="px-3 text-xs"
                style={{ color: 'var(--color-text-tertiary)' }}
                data-testid={partialError ? 'knowledge-related-partial-error' : 'knowledge-related-error'}
              >
                {partialError
                  ? t('dashboard.widgets.knowledgeRelatedStock.partialFailed')
                  : t('dashboard.widgets.knowledgeRelatedStock.failed')}{' '}
                <button type="button" className="knowledge-link-button tap-target" onClick={refetch}>
                  {t('dashboard.widgets.knowledgeRelatedStock.retry')}
                </button>
              </p>
            ) : null}
            {!hasSymbols ? (
              <p className="px-3 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>
                {t('dashboard.widgets.knowledgeRelatedStock.noSymbols')}
              </p>
            ) : notes.length > 0 ? (
              notes.map((note) => (
                <button
                  key={note.path}
                  type="button"
                  onClick={() => navigate(`/knowledge?note=${encodeURIComponent(note.path)}`)}
                  className="block w-full clips-focus-ring px-3 py-1.5 text-left hover:bg-[var(--color-bg-hover)]"
                >
                  <div className="flex items-center gap-1.5">
                    <span
                      className="rounded px-1 text-[10px] uppercase tracking-wide"
                      style={{ color: 'var(--color-text-tertiary)', border: '1px solid var(--color-border-muted)' }}
                    >
                      {note.type ?? t('dashboard.widgets.knowledgeRelatedStock.kindNote')}
                    </span>
                    <span className="truncate text-xs">{note.title}</span>
                  </div>
                  <div
                    className="flex items-baseline gap-2 text-[11px]"
                    style={{ color: 'var(--color-text-tertiary)' }}
                  >
                    <span className="truncate">{note.symbols.join(' · ')}</span>
                    {note.updated ? (
                      <span className="ml-auto shrink-0">{relativeTime(note.updated, locale, now)}</span>
                    ) : null}
                  </div>
                </button>
              ))
            ) : error ? null : (
              <div className="px-3">
                <p className="text-xs" style={{ color: 'var(--color-text-tertiary)' }}>
                  {t('dashboard.widgets.knowledgeRelatedStock.empty')}
                </p>
                <p className="text-[11px]" style={{ color: 'var(--color-text-tertiary)' }}>
                  {t('dashboard.widgets.knowledgeRelatedStock.emptyHint')}
                </p>
              </div>
            )}
          </>
        )}
      </div>
    </div>
  );
}

function useKnowledgeRelatedStock(limit: number) {
  const { watchlist, portfolio } = useDashboardContext();
  const symbols = useMemo(() => {
    const seen = new Set<string>();
    for (const row of [...watchlist.rows, ...portfolio.rows]) {
      const symbol = String(row.symbol ?? '').trim().toUpperCase();
      if (symbol) seen.add(symbol);
      if (seen.size >= RELATED_SYMBOL_LIMIT) break;
    }
    return Array.from(seen);
  }, [watchlist.rows, portfolio.rows]);

  const results = useQueries({
    queries: symbols.map((symbol) => ({
      queryKey: queryKeys.knowledge.related(symbol),
      queryFn: () => relatedVaultNotes({ symbol }),
      staleTime: 60_000,
    })),
  });

  const notes = useMemo(() => {
    const groups: RelatedGroup[] = symbols.map((symbol, i) => ({
      symbol,
      items: results[i]?.data?.items ?? [],
    }));
    return mergeRelatedNotes(groups, limit);
  }, [symbols, results, limit]);

  // The lists that name the symbols are still arriving: an empty board now is
  // not "nothing related", it is "not known yet".
  const listsLoading = symbols.length === 0 && (watchlist.loading || portfolio.loading);
  const summary = summarizeRelatedQueries(results);

  return {
    notes,
    loading: listsLoading || summary.loading,
    error: summary.error,
    partialError: summary.partialError,
    hasSymbols: symbols.length > 0,
    refetch: () => {
      // Retry the failed symbols; the successful rows stay readable meanwhile.
      for (const result of results) if (result.isError) void result.refetch();
    },
  };
}

function KnowledgeRelatedStockWidget({ instance }: WidgetRenderProps<RelatedStockConfig>) {
  const limit = instance.config?.limit ?? 6;
  const board = useKnowledgeRelatedStock(limit);
  return <KnowledgeRelatedStockView {...board} />;
}

registerWidget<RelatedStockConfig>({
  type: 'knowledge.relatedStock',
  titleKey: 'dashboard.widgets.knowledgeRelatedStock.title',
  descriptionKey: 'dashboard.widgets.knowledgeRelatedStock.description',
  category: 'intel',
  icon: LibraryBig,
  component: KnowledgeRelatedStockWidget,
  defaultConfig: { limit: 6 },
  defaultSize: { w: 4, h: 20 },
  minSize: { w: 3, h: 10 },
});

export default KnowledgeRelatedStockWidget;
