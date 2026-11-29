/**
 * The reading pane: one note, its properties, and its markdown.
 *
 * Frontmatter is drawn as a row of properties above the prose rather than left
 * in the text as a `---` block: the agent writes it for retrieval, and in a
 * reader it is the note's badge line (what kind of note this is, and which
 * instrument it is about).
 */
import { useTranslation } from 'react-i18next';
import { useQuery } from '@tanstack/react-query';
import { ArrowLeft, FileWarning } from 'lucide-react';

import { queryKeys } from '@/lib/queryKeys';
import { relativeTime } from '@/lib/format';
import { useLocale } from '@/hooks/useLocale';
import { useNow } from '@/hooks/useNow';
import type { VaultFrontmatter } from '../utils/api';
import { readVaultNote } from '../utils/api';
import { splitFrontmatter, type VaultNode } from '../utils/vaultTree';
import NoteMarkdown from './NoteMarkdown';

/** The badge line: a note's own kind, then what it is about. */
function properties(frontmatter: VaultFrontmatter | null | undefined): string[] {
  if (!frontmatter) return [];
  const out: string[] = [];
  if (typeof frontmatter.type === 'string' && frontmatter.type) out.push(frontmatter.type);
  for (const key of ['symbols', 'sectors', 'tags'] as const) {
    const values = frontmatter[key];
    if (Array.isArray(values)) {
      for (const value of values) if (typeof value === 'string' && value) out.push(value);
    }
  }
  return out;
}

export default function NotePane({
  path,
  node,
  onBack,
}: {
  path: string;
  /** The tree's row for this note: title, mtime and frontmatter, already read. */
  node: VaultNode | undefined;
  onBack: () => void;
}) {
  const { t } = useTranslation();
  const locale = useLocale();
  const now = useNow();
  const { data, isPending, isError, refetch } = useQuery({
    queryKey: queryKeys.knowledge.note(path),
    queryFn: () => readVaultNote(path),
  });

  const badges = properties(node?.frontmatter);
  const title = node?.title || data?.title || node?.name || path;
  const updated = node?.updated ? relativeTime(node.updated, locale, now) : '';

  return (
    <article className="knowledge-note">
      <header className="knowledge-note-header">
        <button type="button" className="knowledge-back tap-target" onClick={onBack}>
          <ArrowLeft size={14} aria-hidden="true" />
          {t('knowledge.note.back')}
        </button>
        <h1 className="knowledge-note-title">{title}</h1>
        <div className="knowledge-note-meta">
          <span className="knowledge-note-path">{path}</span>
          {updated ? (
            <span>{t('knowledge.note.updated', { time: updated })}</span>
          ) : null}
        </div>
        {badges.length > 0 ? (
          <div className="knowledge-note-properties">
            {badges.map((badge) => (
              <span key={badge} className="knowledge-chip">
                {badge}
              </span>
            ))}
          </div>
        ) : null}
      </header>

      <div className="knowledge-note-body">
        {isPending ? (
          <p className="knowledge-note-status">{t('knowledge.note.loading')}</p>
        ) : isError ? (
          <div className="knowledge-note-status">
            <FileWarning size={16} aria-hidden="true" />
            <span>{t('knowledge.note.failed')}</span>
            <button type="button" className="knowledge-link-button" onClick={() => void refetch()}>
              {t('knowledge.retry')}
            </button>
          </div>
        ) : (
          <>
            {data.truncated ? (
              <p className="knowledge-note-status knowledge-note-truncated">
                {t('knowledge.note.truncated')}
              </p>
            ) : null}
            <NoteMarkdown notePath={path} content={splitFrontmatter(data.text).body} />
          </>
        )}
      </div>
    </article>
  );
}
