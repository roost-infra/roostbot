/**
 * What surrounds the open note: the notes that link here, the notes it links
 * to, and its tags.
 *
 * The panel reads `/knowledge/backlinks`, which the server answers from the
 * derived index. Its rows are buttons like the tree's: opening one changes the
 * page's `?note=`, so Back still walks the reading history.
 */
import { useTranslation } from 'react-i18next';
import { useQuery } from '@tanstack/react-query';
import { ArrowDownLeft, ArrowUpRight, Hash, RefreshCw } from 'lucide-react';

import { queryKeys } from '@/lib/queryKeys';
import { readVaultBacklinks, type VaultLinkRef } from '../utils/api';

function labelOf(link: VaultLinkRef): string {
  if (link.title) return link.title;
  const name = link.path.split('/').pop() ?? link.path;
  return name.replace(/\.md$/i, '');
}

function LinkList({
  links,
  onOpenNote,
}: {
  links: readonly VaultLinkRef[];
  onOpenNote: (path: string) => void;
}) {
  const { t } = useTranslation();
  if (links.length === 0) {
    return <p className="knowledge-context-empty">{t('knowledge.context.empty')}</p>;
  }
  return (
    <ul className="knowledge-context-links">
      {links.map((link) => (
        <li key={`${link.kind ?? 'wikilink'}:${link.path}`}>
          <button type="button" className="knowledge-context-link" onClick={() => onOpenNote(link.path)}>
            <span className="knowledge-context-link-title">{labelOf(link)}</span>
            <span className="knowledge-context-link-path">{link.path}</span>
          </button>
        </li>
      ))}
    </ul>
  );
}

export default function NoteContextPane({
  path,
  onOpenNote,
}: {
  path: string;
  onOpenNote: (path: string) => void;
}) {
  const { t } = useTranslation();
  const { data, isPending, isError, refetch } = useQuery({
    queryKey: queryKeys.knowledge.backlinks(path),
    queryFn: () => readVaultBacklinks(path),
  });

  return (
    <aside className="knowledge-context-pane" aria-label={t('knowledge.context.title')}>
      {isPending ? (
        <p className="knowledge-context-status">{t('knowledge.context.loading')}</p>
      ) : isError ? (
        <div className="knowledge-context-status">
          <span>{t('knowledge.context.failed')}</span>
          <button type="button" className="knowledge-link-button" onClick={() => void refetch()}>
            <RefreshCw size={12} aria-hidden="true" />
            {t('knowledge.retry')}
          </button>
        </div>
      ) : (
        <>
          <section className="knowledge-context-section">
            <h2 className="knowledge-context-heading">
              <ArrowDownLeft size={12} aria-hidden="true" />
              {t('knowledge.context.backlinks')}
              <span className="knowledge-context-count">{data.backlinks.length}</span>
            </h2>
            <LinkList links={data.backlinks} onOpenNote={onOpenNote} />
          </section>

          <section className="knowledge-context-section">
            <h2 className="knowledge-context-heading">
              <ArrowUpRight size={12} aria-hidden="true" />
              {t('knowledge.context.outlinks')}
              <span className="knowledge-context-count">{data.outlinks.length}</span>
            </h2>
            <LinkList links={data.outlinks} onOpenNote={onOpenNote} />
          </section>

          <section className="knowledge-context-section">
            <h2 className="knowledge-context-heading">
              <Hash size={12} aria-hidden="true" />
              {t('knowledge.context.tags')}
            </h2>
            {data.tags.length === 0 ? (
              <p className="knowledge-context-empty">{t('knowledge.context.empty')}</p>
            ) : (
              <div className="knowledge-note-properties">
                {data.tags.map((tag) => (
                  <span key={tag} className="knowledge-chip">
                    {tag}
                  </span>
                ))}
              </div>
            )}
          </section>
        </>
      )}
    </aside>
  );
}
