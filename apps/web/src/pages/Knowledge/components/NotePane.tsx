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
import { ArrowLeft, FileWarning, History, Pencil, RotateCcw, Save, Trash2, X } from 'lucide-react';

import { queryKeys } from '@/lib/queryKeys';
import { relativeTime } from '@/lib/format';
import { useLocale } from '@/hooks/useLocale';
import { useNow } from '@/hooks/useNow';
import type { VaultFrontmatter } from '../utils/api';
import {
  deleteVaultNote,
  readVaultNote,
  readVaultVersion,
  readVaultVersions,
  renameVaultNote,
  restoreVaultVersion,
  writeVaultNote,
} from '../utils/api';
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
  const [historyOpen, setHistoryOpen] = useState(false);
  const [selectedVersion, setSelectedVersion] = useState<string | null>(null);
  const editing = draft !== null;

  const history = useQuery({
    queryKey: queryKeys.knowledge.versions(path),
    queryFn: () => readVaultVersions(path),
    enabled: historyOpen,
  });

  const version = useQuery({
    queryKey: queryKeys.knowledge.version(path, selectedVersion ?? ''),
    queryFn: () => readVaultVersion(path, selectedVersion ?? ''),
    enabled: historyOpen && selectedVersion !== null,
  });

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

  const restore = useMutation({
    mutationFn: (hash: string) => restoreVaultVersion(path, hash),
    onSuccess: async () => {
      setActionError(null);
      setDraft(null);
      setPreviewing(false);
      setSelectedVersion(null);
      setHistoryOpen(false);
      // Restore rewrote the file: tree, note, backlinks and graph are stale.
      await queryClient.invalidateQueries({ queryKey: queryKeys.knowledge.all });
    },
    onError: (error) =>
      setActionError(error instanceof Error ? error.message : t('knowledge.history.restoreFailed')),
  });

  const issues = useMemo(() => (draft === null ? [] : frontmatterIssues(draft)), [draft]);
  const previewBody = useMemo(
    () => (draft === null ? '' : splitFrontmatter(draft).body),
    [draft],
  );

  const versionRows = history.data?.versions ?? [];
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
                <button
                  type="button"
                  className={`knowledge-action tap-target${historyOpen ? ' is-active' : ''}`}
                  aria-pressed={historyOpen}
                  onClick={() => setHistoryOpen((open) => !open)}
                >
                  <History size={13} aria-hidden="true" />
                  {t('knowledge.history.action')}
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

      {historyOpen ? (
        <section className="knowledge-history" aria-label={t('knowledge.history.title')}>
          <div className="knowledge-history-head">
            <h2>{t('knowledge.history.title')}</h2>
            <button
              type="button"
              className="knowledge-action tap-target"
              onClick={() => setHistoryOpen(false)}
            >
              <X size={13} aria-hidden="true" />
              {t('knowledge.history.close')}
            </button>
          </div>
          {history.isPending ? (
            <p className="knowledge-history-status">{t('knowledge.history.loading')}</p>
          ) : history.isError ? (
            <div className="knowledge-history-status">
              <span>{t('knowledge.history.failed')}</span>
              <button type="button" className="knowledge-link-button" onClick={() => void history.refetch()}>
                {t('knowledge.retry')}
              </button>
            </div>
          ) : versionRows.length === 0 ? (
            <p className="knowledge-history-status">{t('knowledge.history.empty')}</p>
          ) : (
            <div className="knowledge-history-body">
              <ul className="knowledge-history-list">
                {versionRows.map((entry) => {
                  const when = entry.created_at
                    ? relativeTime(entry.created_at, locale, now)
                    : entry.created_at;
                  return (
                    <li key={entry.content_hash}>
                      <button
                        type="button"
                        className={`knowledge-history-row tap-target${
                          selectedVersion === entry.content_hash ? ' is-active' : ''
                        }`}
                        aria-pressed={selectedVersion === entry.content_hash}
                        onClick={() => setSelectedVersion(entry.content_hash)}
                      >
                        <span className="knowledge-history-when">{when}</span>
                        {entry.actor ? (
                          <span className="knowledge-history-actor">{entry.actor}</span>
                        ) : null}
                        <span className="knowledge-history-hash">
                          {entry.content_hash.slice(0, 8)}
                        </span>
                      </button>
                    </li>
                  );
                })}
              </ul>
              <div className="knowledge-history-preview">
                {selectedVersion === null ? (
                  <p className="knowledge-history-status">{t('knowledge.history.pick')}</p>
                ) : version.isPending ? (
                  <p className="knowledge-history-status">{t('knowledge.history.loadingVersion')}</p>
                ) : version.isError ? (
                  <p className="knowledge-history-status">{t('knowledge.history.failed')}</p>
                ) : version.data ? (
                  <>
                    <p className="knowledge-history-status">
                      {t('knowledge.history.viewing', {
                        time: version.data.created_at
                          ? relativeTime(version.data.created_at, locale, now)
                          : version.data.content_hash.slice(0, 8),
                      })}
                    </p>
                    <pre className="knowledge-history-content">{version.data.content}</pre>
                    <button
                      type="button"
                      className="knowledge-action knowledge-action-primary tap-target"
                      disabled={restore.isPending}
                      onClick={() => restore.mutate(version.data.content_hash)}
                    >
                      <RotateCcw size={13} aria-hidden="true" />
                      {restore.isPending
                        ? t('knowledge.history.restoring')
                        : t('knowledge.history.restore')}
                    </button>
                  </>
                ) : null}
              </div>
            </div>
          )}
        </section>
      ) : null}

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
