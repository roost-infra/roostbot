/**
 * The reading/editing pane: one note, its properties, its markdown, and (once
 * the note is open) the links around it.
 *
 * Frontmatter is drawn as a row of properties above the prose rather than left
 * in the text as a `---` block. In edit mode the whole file — frontmatter block
 * and all — is the textarea's value, because the file is the only truth; the
 * hints below the editor are checks, never a gate, and the server still owns
 * validation on save.
 *
 * The editor is a plain textarea on purpose. The app's Monaco viewer is the
 * file panel's code editor and fetches its runtime from a CDN on mount; a
 * note's prose is a plain markdown body, and P1 gets a lossless round-trip (the
 * whole file is the textarea's value) without a second editor stack or a
 * network round-trip before the first keystroke. The preview beside it is the
 * same renderer the reader uses.
 */
import { useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowLeft, FileWarning, Pencil, Save, Trash2, X } from 'lucide-react';

import { queryKeys } from '@/lib/queryKeys';
import { relativeTime } from '@/lib/format';
import { useLocale } from '@/hooks/useLocale';
import { useNow } from '@/hooks/useNow';
import type { VaultFrontmatter } from '../utils/api';
import { deleteVaultNote, readVaultNote, renameVaultNote, writeVaultNote } from '../utils/api';
import { splitFrontmatter, type VaultNode } from '../utils/vaultTree';
import { frontmatterIssues, type FrontmatterIssue } from '../utils/frontmatter';
import NoteMarkdown from './NoteMarkdown';
import NoteContextPane from './NoteContextPane';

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

function issueKey(code: FrontmatterIssue['code']): string {
  switch (code) {
    case 'missing':
      return 'knowledge.editor.issues.missing';
    case 'unclosed':
      return 'knowledge.editor.issues.unclosed';
    case 'typeMissing':
      return 'knowledge.editor.issues.typeMissing';
    case 'typeUnknown':
      return 'knowledge.editor.issues.typeUnknown';
    case 'entityMissingSymbols':
      return 'knowledge.editor.issues.entityMissingSymbols';
    case 'sectorMissingSectors':
      return 'knowledge.editor.issues.sectorMissingSectors';
    case 'listExpected':
      return 'knowledge.editor.issues.listExpected';
    case 'badConfidence':
      return 'knowledge.editor.issues.badConfidence';
    case 'badDate':
      return 'knowledge.editor.issues.badDate';
  }
}

export default function NotePane({
  path,
  node,
  onBack,
  onOpenNote,
  onPathChange,
  onDeleted,
}: {
  path: string;
  /** The tree's row for this note: title, mtime and frontmatter, already read. */
  node: VaultNode | undefined;
  onBack: () => void;
  /** Open another note from the backlink/outlink panes. */
  onOpenNote: (path: string) => void;
  /** A rename moved this note; update `?note=` and the tree. */
  onPathChange: (path: string) => void;
  /** The note was deleted; close the pane. */
  onDeleted: () => void;
}) {
  const { t } = useTranslation();
  const locale = useLocale();
  const now = useNow();
  const queryClient = useQueryClient();
  const { data, isPending, isError, refetch } = useQuery({
    queryKey: queryKeys.knowledge.note(path),
    queryFn: () => readVaultNote(path),
  });

  const [draft, setDraft] = useState<string | null>(null);
  const [previewing, setPreviewing] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  const editing = draft !== null;

  const save = useMutation({
    mutationFn: (text: string) => writeVaultNote(path, text),
    onSuccess: async () => {
      setDraft(null);
      setPreviewing(false);
      setActionError(null);
      // The file changed, so the tree's title/mtime, the note, its backlinks
      // and the graph are all stale. One prefix invalidation refreshes them.
      await queryClient.invalidateQueries({ queryKey: queryKeys.knowledge.all });
    },
    onError: (error) => setActionError(error instanceof Error ? error.message : t('knowledge.editor.saveFailed')),
  });

  const remove = useMutation({
    mutationFn: () => deleteVaultNote(path),
    onSuccess: async () => {
      await queryClient.invalidateQueries({ queryKey: queryKeys.knowledge.all });
      onDeleted();
    },
    onError: (error) => setActionError(error instanceof Error ? error.message : t('knowledge.delete.failed')),
  });

  const rename = useMutation({
    mutationFn: (next: string) => renameVaultNote(path, next),
    onSuccess: async (_result, next) => {
      setActionError(null);
      onPathChange(next);
      await queryClient.invalidateQueries({ queryKey: queryKeys.knowledge.all });
    },
    onError: (error) => setActionError(error instanceof Error ? error.message : t('knowledge.rename.failed')),
  });

  const issues = useMemo(() => (draft === null ? [] : frontmatterIssues(draft)), [draft]);
  const previewBody = useMemo(
    () => (draft === null ? '' : splitFrontmatter(draft).body),
    [draft],
  );

  const badges = properties(node?.frontmatter);
  const title = node?.title || data?.title || node?.name || path;
  const updated = node?.updated ? relativeTime(node.updated, locale, now) : '';

  const startEditing = () => {
    if (!data) return;
    save.reset();
    setActionError(null);
    setPreviewing(false);
    setDraft(data.text);
  };

  const cancelEditing = () => {
    save.reset();
    setActionError(null);
    setPreviewing(false);
    setDraft(null);
  };

  const askRename = () => {
    const next = window.prompt(t('knowledge.rename.prompt'), path);
    if (!next || next === path) return;
    rename.mutate(next.trim().replace(/^\/+/, ''));
  };

  const askDelete = () => {
    if (!window.confirm(t('knowledge.delete.confirm', { path }))) return;
    remove.mutate();
  };

  return (
    <article className="knowledge-note">
      <header className="knowledge-note-header">
        <button type="button" className="knowledge-back tap-target" onClick={onBack}>
          <ArrowLeft size={14} aria-hidden="true" />
          {t('knowledge.note.back')}
        </button>
        <div className="knowledge-note-titlebar">
          <h1 className="knowledge-note-title">{title}</h1>
          <div className="knowledge-note-actions">
            {editing ? (
              <>
                <button
                  type="button"
                  className={`knowledge-action tap-target${previewing ? ' is-active' : ''}`}
                  onClick={() => setPreviewing(true)}
                >
                  {t('knowledge.editor.tabPreview')}
                </button>
                <button
                  type="button"
                  className={`knowledge-action tap-target${previewing ? '' : ' is-active'}`}
                  onClick={() => setPreviewing(false)}
                >
                  {t('knowledge.editor.tabEdit')}
                </button>
                <button
                  type="button"
                  className="knowledge-action knowledge-action-primary tap-target"
                  disabled={save.isPending}
                  onClick={() => (draft === null ? undefined : save.mutate(draft))}
                >
                  <Save size={13} aria-hidden="true" />
                  {save.isPending ? t('knowledge.editor.saving') : t('knowledge.editor.save')}
                </button>
                <button type="button" className="knowledge-action tap-target" onClick={cancelEditing}>
                  <X size={13} aria-hidden="true" />
                  {t('knowledge.editor.cancel')}
                </button>
              </>
            ) : (
              <>
                <button
                  type="button"
                  className="knowledge-action knowledge-action-primary tap-target"
                  disabled={isPending || isError}
                  onClick={startEditing}
                >
                  <Pencil size={13} aria-hidden="true" />
                  {t('knowledge.editor.edit')}
                </button>
                <button type="button" className="knowledge-action tap-target" onClick={askRename}>
                  {t('knowledge.rename.action')}
                </button>
                <button
                  type="button"
                  className="knowledge-action tap-target"
                  disabled={remove.isPending}
                  onClick={askDelete}
                >
                  <Trash2 size={13} aria-hidden="true" />
                  {t('knowledge.delete.action')}
                </button>
              </>
            )}
          </div>
        </div>
        <div className="knowledge-note-meta">
          <span className="knowledge-note-path">{path}</span>
          {updated ? <span>{t('knowledge.note.updated', { time: updated })}</span> : null}
          {save.isSuccess && !editing ? (
            <span className="knowledge-note-saved">{t('knowledge.editor.saved')}</span>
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
        {actionError ? (
          <p className="knowledge-note-error" role="alert">
            {actionError}
          </p>
        ) : null}
      </header>

      <div className="knowledge-note-main">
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
          ) : editing && draft !== null ? (
            <>
              {previewing ? (
                <NoteMarkdown notePath={path} content={previewBody} />
              ) : (
                <textarea
                  className="knowledge-editor-textarea"
                  aria-label={t('knowledge.editor.label')}
                  spellCheck={false}
                  value={draft}
                  onChange={(event) => setDraft(event.target.value)}
                />
              )}
              {issues.length > 0 ? (
                <section className="knowledge-editor-checks" aria-label={t('knowledge.editor.checks')}>
                  <h2>{t('knowledge.editor.checks')}</h2>
                  <ul>
                    {issues.map((issue) => (
                      <li key={`${issue.field}:${issue.code}`}>
                        {t(issueKey(issue.code), { field: issue.field, value: issue.value ?? '' })}
                      </li>
                    ))}
                  </ul>
                </section>
              ) : null}
            </>
          ) : (
            <>
              {data?.truncated ? (
                <p className="knowledge-note-status knowledge-note-truncated">
                  {t('knowledge.note.truncated')}
                </p>
              ) : null}
              <NoteMarkdown notePath={path} content={splitFrontmatter(data?.text ?? '').body} />
            </>
          )}
        </div>

        <NoteContextPane path={path} onOpenNote={onOpenNote} />
      </div>
    </article>
  );
}
