/**
 * `⌘K`: find a note by any word in it.
 *
 * The vault has no index (P0 reads the files themselves), so the server scans
 * up to 200 files per search. That makes the query debounced and one-per-typed
 * word: ranking the whole tree on every keystroke would spend the scan on
 * prefixes nobody meant.
 */
import { useEffect, useMemo, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { useQuery } from '@tanstack/react-query';
import { Search, X } from 'lucide-react';

import { queryKeys } from '@/lib/queryKeys';
import { searchVault } from '../utils/api';
import { findNote, flattenNotes, type VaultNode } from '../utils/vaultTree';

const DEBOUNCE_MS = 250;

export default function SearchPalette({
  open,
  nodes,
  onClose,
  onOpenNote,
}: {
  open: boolean;
  /** The tree, read for the titles search hits do not carry. */
  nodes: readonly VaultNode[];
  onClose: () => void;
  onOpenNote: (path: string) => void;
}) {
  const { t } = useTranslation();
  const [query, setQuery] = useState('');
  const [settled, setSettled] = useState('');
  const inputRef = useRef<HTMLInputElement>(null);

  // A fresh palette starts empty, and takes the keyboard.
  useEffect(() => {
    if (!open) return;
    setQuery('');
    setSettled('');
    inputRef.current?.focus();
  }, [open]);

  useEffect(() => {
    const trimmed = query.trim();
    const timer = setTimeout(() => setSettled(trimmed), DEBOUNCE_MS);
    return () => clearTimeout(timer);
  }, [query]);

  const { data, isFetching, isError } = useQuery({
    queryKey: queryKeys.knowledge.search(settled),
    queryFn: () => searchVault(settled),
    enabled: open && settled.length > 0,
    staleTime: 30_000,
  });

  const titles = useMemo(() => {
    const map = new Map<string, string>();
    for (const note of flattenNotes(nodes)) map.set(note.path, note.title || note.name);
    return map;
  }, [nodes]);

  if (!open) return null;

  const hits = data?.items ?? [];

  return (
    <div className="knowledge-palette-backdrop" role="dialog" aria-modal="true" aria-label={t('knowledge.search.title')}>
      {/* Clicking the ground dismisses, as a palette's does; the panel stops it. */}
      <button type="button" className="knowledge-palette-dismiss" tabIndex={-1} aria-hidden="true" onClick={onClose} />
      <div className="knowledge-palette">
        <div className="knowledge-palette-input">
          <Search size={14} aria-hidden="true" />
          <input
            ref={inputRef}
            value={query}
            onChange={(e) => setQuery(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === 'Escape') onClose();
              if (e.key === 'Enter' && hits[0]) onOpenNote(hits[0].path);
            }}
            placeholder={t('knowledge.search.placeholder')}
            aria-label={t('knowledge.search.placeholder')}
          />
          <button type="button" className="knowledge-palette-close tap-target" onClick={onClose} aria-label={t('knowledge.search.close')}>
            <X size={14} />
          </button>
        </div>

        <div className="knowledge-palette-results">
          {!settled ? (
            <p className="knowledge-palette-hint">{t('knowledge.search.hint')}</p>
          ) : isError ? (
            <p className="knowledge-palette-hint">{t('knowledge.search.failed')}</p>
          ) : isFetching && hits.length === 0 ? (
            <p className="knowledge-palette-hint">{t('knowledge.search.searching')}</p>
          ) : hits.length === 0 ? (
            <p className="knowledge-palette-hint">{t('knowledge.search.noResults')}</p>
          ) : (
            <ul>
              {hits.map((hit) => {
                // A hit's title is not in the search answer: read it off the
                // tree, and fall back to the note's own last segment.
                const title = titles.get(hit.path) ?? findNote(nodes, hit.path)?.name ?? hit.path;
                return (
                  <li key={hit.path}>
                    <button type="button" onClick={() => onOpenNote(hit.path)}>
                      <span className="knowledge-palette-hit-title">{title}</span>
                      <span className="knowledge-palette-hit-path">{hit.path}</span>
                      {hit.snippet ? <span className="knowledge-palette-hit-snippet">{hit.snippet}</span> : null}
                    </button>
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      </div>
    </div>
  );
}
