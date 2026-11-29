/**
 * `/knowledge`: the vault the agent writes, read as a notebook.
 *
 * Left is the folder tree, right is the note, `⌘K` searches both. Read-only on
 * purpose (docs/adr/0020): notes are titled, tagged and cross-linked by the
 * agent as it writes them, and a plain textarea here would produce notes its own
 * retrieval ranks badly. Writing stays in the conversation; this page is the
 * window onto what was written.
 *
 * The open note lives in the address bar (`?note=entities/x.md`) rather than in
 * state, so a note is a link somebody can send, Back walks the notes read, and a
 * `[[wiki link]]` inside a note is just another one of those addresses.
 */
import { useCallback, useEffect, useMemo, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useSearchParams } from 'react-router';
import { useQuery } from '@tanstack/react-query';
import { LibraryBig, RefreshCw, Search } from 'lucide-react';

import { queryKeys } from '@/lib/queryKeys';
import { useIsMobile } from '@/hooks/useIsMobile';
import { EmptyState } from '@/pages/Plugins/components/EmptyState';
import { VAULT_DEPTH, listVaultNotes } from './utils/api';
import { buildVaultTree, findNote } from './utils/vaultTree';
import VaultTree from './components/VaultTree';
import NotePane from './components/NotePane';
import SearchPalette from './components/SearchPalette';
import './Knowledge.css';

export default function Knowledge() {
  const { t } = useTranslation();
  const isMobile = useIsMobile();
  const [searchParams, setSearchParams] = useSearchParams();
  const selectedPath = searchParams.get('note');
  const [collapsed, setCollapsed] = useState<ReadonlySet<string>>(() => new Set());
  const [paletteOpen, setPaletteOpen] = useState(false);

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
      setSearchParams(next);
      setPaletteOpen(false);
    },
    [searchParams, setSearchParams],
  );

  // Closing a note leaves the address that has nothing open, rather than a
  // `?note=` pointing at nothing.
  const closeNote = useCallback(() => {
    const next = new URLSearchParams(searchParams);
    next.delete('note');
    setSearchParams(next);
  }, [searchParams, setSearchParams]);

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
  // On a phone one pane at a time: opening a note takes the screen, and Back
  // returns to the tree. A desktop keeps both, so a note is read beside its
  // neighbours.
  const showTree = !isMobile || !selectedPath;
  const showNote = !isMobile || !!selectedPath;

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

      {showNote ? (
        <div className="knowledge-note-pane">
          {selectedPath ? (
            <NotePane
              path={selectedPath}
              node={selected}
              onBack={closeNote}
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
