/**
 * `/knowledge`: the vault the agent writes, as a notebook with an editor.
 *
 * Left is the folder tree, right is the note, `⌘K` searches both, and a
 * `?view=graph` tab draws the note↔symbol↔sector links. P0 was read-only
 * (docs/adr/0020); P1 lets the reader edit the same files the agent writes, so
 * the page and the sandbox never disagree about what a note says.
 *
 * The open note lives in the address bar (`?note=entities/x.md`) rather than in
 * state, so a note is a link somebody can send, Back walks the notes read, and a
 * `[[wiki link]]` inside a note is just another one of those addresses.
 */
import { useCallback, useEffect, useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useSearchParams } from 'react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Download, LibraryBig, Network, Plus, RefreshCw, Search } from 'lucide-react';

import { queryKeys } from '@/lib/queryKeys';
import { useIsMobile } from '@/hooks/useIsMobile';
import { EmptyState } from '@/pages/Plugins/components/EmptyState';
import { VAULT_DEPTH, exportVault, listVaultNotes, writeVaultNote } from './utils/api';
import { buildVaultTree, findNote } from './utils/vaultTree';
import VaultTree from './components/VaultTree';
import NotePane from './components/NotePane';
import SearchPalette from './components/SearchPalette';
import GraphPane from './components/KnowledgeGraph';
import './Knowledge.css';

/** The skeleton a brand-new note starts from; the editor owns the rest. */
function newNoteTemplate(path: string): string {
  const name = (path.split('/').pop() ?? path).replace(/\.md$/i, '');
  const today = new Date().toISOString().slice(0, 10);
  return `---\ntitle: ${name}\ntype: note\ncreated: ${today}\nupdated: ${today}\n---\n\n`;
}

export default function Knowledge() {
  const { t } = useTranslation();
  const isMobile = useIsMobile();
  const queryClient = useQueryClient();
  const [searchParams, setSearchParams] = useSearchParams();
  const selectedPath = searchParams.get('note');
  const graphView = searchParams.get('view') === 'graph';
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(() => new Set());
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [exporting, setExporting] = useState(false);
  const [exportError, setExportError] = useState(false);

  const { data, isPending, isError, refetch } = useQuery({
    queryKey: queryKeys.knowledge.notes(VAULT_DEPTH),
    queryFn: listVaultNotes,
  });

  const tree = useMemo(() => buildVaultTree(data?.notes ?? []), [data]);
  const selected = selectedPath ? findNote(tree, selectedPath) : undefined;

  const openNote = useCallback(
    (path: string) => {
      const next = new URLSearchParams(searchParams);
      next.set('note', path);
      next.delete('view');
      setSearchParams(next);
      setPaletteOpen(false);
    },
    [searchParams, setSearchParams],
  );

  const toggleGraph = useCallback(() => {
    const next = new URLSearchParams(searchParams);
    if (graphView) next.delete('view');
    else next.set('view', 'graph');
    setSearchParams(next);
  }, [graphView, searchParams, setSearchParams]);

  // Closing a note leaves the address that has nothing open, rather than a
  // `?note=` pointing at nothing.
  const closeNote = useCallback(() => {
    const next = new URLSearchParams(searchParams);
    next.delete('note');
    next.delete('view');
    setSearchParams(next);
  }, [searchParams, setSearchParams]);

  const createNote = useMutation({
    mutationFn: (path: string) => writeVaultNote(path, newNoteTemplate(path)),
    onSuccess: async (_data, path) => {
      await queryClient.invalidateQueries({ queryKey: queryKeys.knowledge.all });
      openNote(path);
    },
  });

  const askNewNote = () => {
    const path = window.prompt(t('knowledge.newNote.prompt'), 'notes/untitled.md');
    const clean = path?.trim().replace(/^\/+/, '');
    if (!clean) return;
    createNote.mutate(/\.md$/i.test(clean) ? clean : `${clean}.md`);
  };

  // The export route wants a Bearer token, so fetch the archive through the
  // API client and hand the Blob to a synthetic download.
  const downloadVault = async () => {
    setExporting(true);
    setExportError(false);
    try {
      const blob = await exportVault();
      const url = URL.createObjectURL(blob);
      const anchor = document.createElement('a');
      anchor.href = url;
      anchor.download = 'knowledge.tar';
      document.body.appendChild(anchor);
      anchor.click();
      anchor.remove();
      URL.revokeObjectURL(url);
    } catch {
      setExportError(true);
    } finally {
      setExporting(false);
    }
  };

  const toggleFolder = useCallback((path: string) => {
    setCollapsed((prev) => {
      const next = new Set(prev);
      if (next.has(path)) next.delete(path);
      else next.add(path);
      return next;
    });
  }, []);

  // ⌘K / Ctrl-K anywhere on the page, Escape to leave the palette.
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === 'k') {
        event.preventDefault();
        setPaletteOpen((open) => !open);
        return;
      }
      if (event.key === 'Escape') setPaletteOpen(false);
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, []);

  const isEmpty = !isPending && !isError && tree.length === 0;
  // On a phone one pane at a time: opening a note or the graph takes the
  // screen, and Back returns to the tree. A desktop keeps both, so a note is
  // read beside its neighbours.
  const showTree = !isMobile || (!selectedPath && !graphView);
  const showNote = !graphView && (!isMobile || !!selectedPath);
  const showGraph = graphView;

  return (
    <div className="knowledge-page">
      {/* Doubles as the window titlebar in the desktop shell; inert elsewhere. */}
      <div className="chrome-drag-strip" aria-hidden="true" />

      {showTree ? (
        <aside className="knowledge-tree-pane">
          <div className="knowledge-tree-header">
            <h1 className="knowledge-tree-title">
              <LibraryBig size={15} aria-hidden="true" />
              {t('knowledge.title')}
            </h1>
            <button
              type="button"
              className="knowledge-search-trigger tap-target"
              onClick={() => setPaletteOpen(true)}
              aria-label={t('knowledge.search.open')}
            >
              <Search size={13} aria-hidden="true" />
              <span>{t('knowledge.search.trigger')}</span>
              <kbd>⌘K</kbd>
            </button>
            <div className="knowledge-tree-actions">
              <button
                type="button"
                className={`knowledge-tree-action tap-target${graphView ? ' is-active' : ''}`}
                onClick={toggleGraph}
                aria-pressed={graphView}
              >
                <Network size={13} aria-hidden="true" />
                {t('knowledge.graph.title')}
              </button>
              <button
                type="button"
                className="knowledge-tree-action tap-target"
                onClick={askNewNote}
                disabled={createNote.isPending}
              >
                <Plus size={13} aria-hidden="true" />
                {t('knowledge.newNote.action')}
              </button>
              <button
                type="button"
                className="knowledge-tree-action tap-target"
                onClick={() => void downloadVault()}
                disabled={exporting}
              >
                <Download size={13} aria-hidden="true" />
                {exporting ? t('knowledge.export.exporting') : t('knowledge.export.action')}
              </button>
            </div>
            {exportError ? (
              <p className="knowledge-tree-status" role="alert">
                {t('knowledge.export.failed')}
              </p>
            ) : null}
          </div>

          <div className="knowledge-tree-scroll">
            {isPending ? (
              <p className="knowledge-tree-status">{t('knowledge.loading')}</p>
            ) : isError ? (
              <div className="knowledge-tree-status">
                <span>{t('knowledge.failed')}</span>
                <button type="button" className="knowledge-link-button" onClick={() => void refetch()}>
                  <RefreshCw size={12} aria-hidden="true" />
                  {t('knowledge.retry')}
                </button>
              </div>
            ) : isEmpty ? (
              <div className="knowledge-tree-empty">
                <EmptyState message={t('knowledge.empty.hint')} />
              </div>
            ) : (
              <VaultTree
                nodes={tree}
                selectedPath={selectedPath}
                collapsed={collapsed}
                onToggleFolder={toggleFolder}
                onOpenNote={openNote}
              />
            )}
          </div>
        </aside>
      ) : null}

      {showGraph ? (
        <div className="knowledge-note-pane">
          <GraphPane onOpenNote={openNote} />
        </div>
      ) : null}

      {showNote ? (
        <div className="knowledge-note-pane">
          {selectedPath ? (
            <NotePane
              key={selectedPath}
              path={selectedPath}
              node={selected}
              onBack={closeNote}
              onOpenNote={openNote}
              onPathChange={openNote}
              onDeleted={closeNote}
            />
          ) : (
            <div className="knowledge-welcome">
              <p>{t('knowledge.welcome')}</p>
              <p className="knowledge-welcome-hint">{t('knowledge.welcomeHint')}</p>
            </div>
          )}
        </div>
      ) : null}

      <SearchPalette
        open={paletteOpen}
        nodes={tree}
        onClose={() => setPaletteOpen(false)}
        onOpenNote={openNote}
      />
    </div>
  );
}
