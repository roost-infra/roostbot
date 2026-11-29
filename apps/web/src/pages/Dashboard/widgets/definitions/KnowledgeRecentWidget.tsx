/**
 * `knowledge.recent`: what the agent wrote last.
 *
 * The same vault as `/knowledge`, newest first by file mtime — the one thing a
 * dashboard can say about a notebook nobody has opened yet. The tree endpoint
 * already carries every note's mtime, so this is the list request the page makes,
 * re-sorted here: no new backend surface, and no index (P0 reads the files).
 *
 * `knowledge.base` is the older browse-and-search widget and stays as it is;
 * this is a glance, not a second file manager.
 */
import { useMemo } from 'react';
import { useTranslation } from 'react-i18next';
import { useNavigate } from 'react-router';
import { useQuery } from '@tanstack/react-query';
import { LibraryBig } from 'lucide-react';

import { queryKeys } from '@/lib/queryKeys';
import { relativeTime } from '@/lib/format';
import { useLocale } from '@/hooks/useLocale';
import { useNow } from '@/hooks/useNow';
import { VAULT_DEPTH, listVaultNotes } from '@/pages/Knowledge/utils/api';
import { buildVaultTree, flattenNotes, vaultGlyph } from '@/pages/Knowledge/utils/vaultTree';
import { registerWidget } from '../framework/WidgetRegistry';
import type { WidgetRenderProps } from '../types';

type RecentConfig = { limit?: number };

function KnowledgeRecentWidget({ instance }: WidgetRenderProps<RecentConfig>) {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const locale = useLocale();
  const now = useNow();
  const limit = instance.config?.limit ?? 8;

  const { data, isPending, isError } = useQuery({
    queryKey: queryKeys.knowledge.notes(VAULT_DEPTH),
    queryFn: listVaultNotes,
    staleTime: 60_000,
  });

  const recent = useMemo(() => {
    const notes = flattenNotes(buildVaultTree(data?.notes ?? []));
    // A note with no readable mtime sorts last rather than first: `updated` is
    // null when the listing could not stat the file.
    return notes
      .slice()
      .sort((a, b) => (b.updated ? Date.parse(b.updated) : 0) - (a.updated ? Date.parse(a.updated) : 0))
      .slice(0, limit);
  }, [data, limit]);

  const open = (path: string) => navigate(`/knowledge?note=${encodeURIComponent(path)}`);

  return (
    <div className="flex h-full min-h-0 flex-col">
      <div className="flex flex-shrink-0 items-center gap-2 px-3 pt-2.5 pb-1.5">
        <LibraryBig size={14} style={{ color: 'var(--color-accent-primary)' }} />
        <span className="text-xs font-medium">{t('dashboard.widgets.knowledgeRecent.title')}</span>
        <button
          type="button"
          onClick={() => navigate('/knowledge')}
          className="ml-auto rounded px-1 text-[11px] clips-focus-ring tap-target"
          style={{ color: 'var(--color-text-tertiary)' }}
        >
          {t('dashboard.widgets.knowledgeRecent.all')}
        </button>
      </div>

      <div className="min-h-0 flex-1 overflow-auto">
        {isPending ? (
          <p className="px-3 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>
            {t('dashboard.widgets.knowledgeRecent.loading')}
          </p>
        ) : isError ? (
          <p className="px-3 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>
            {t('dashboard.widgets.knowledgeRecent.failed')}
          </p>
        ) : recent.length === 0 ? (
          <p className="px-3 text-xs" style={{ color: 'var(--color-text-tertiary)' }}>
            {t('dashboard.widgets.knowledgeRecent.empty')}
          </p>
        ) : (
          recent.map((note) => (
            <button
              key={note.path}
              type="button"
              onClick={() => open(note.path)}
              className="block w-full clips-focus-ring px-3 py-1.5 text-left hover:bg-[var(--color-bg-hover)]"
            >
              <div className="flex items-center gap-1.5">
                <span
                  className="rounded px-1 text-[10px] uppercase tracking-wide"
                  style={{ color: 'var(--color-text-tertiary)', border: '1px solid var(--color-border-muted)' }}
                >
                  {vaultGlyph(note.kind, note.frontmatter, note.path) === 'stock'
                    ? t('dashboard.widgets.knowledgeRecent.kindStock')
                    : note.frontmatter?.type ?? t('dashboard.widgets.knowledgeRecent.kindNote')}
                </span>
                <span className="truncate text-xs">{note.title || note.name}</span>
              </div>
              <div className="text-[11px]" style={{ color: 'var(--color-text-tertiary)' }}>
                {note.updated ? relativeTime(note.updated, locale, now) : note.path}
              </div>
            </button>
          ))
        )}
      </div>
    </div>
  );
}

registerWidget<RecentConfig>({
  type: 'knowledge.recent',
  titleKey: 'dashboard.widgets.knowledgeRecent.title',
  descriptionKey: 'dashboard.widgets.knowledgeRecent.description',
  category: 'intel',
  icon: LibraryBig,
  component: KnowledgeRecentWidget,
  defaultConfig: { limit: 8 },
  defaultSize: { w: 4, h: 20 },
  minSize: { w: 3, h: 10 },
});

export default KnowledgeRecentWidget;
