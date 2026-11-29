/**
 * The notes a set of the reader's symbols relates to, merged from one
 * `/knowledge/related` answer per symbol.
 *
 * The endpoint answers one selector at a time, so a board with several symbols
 * is several reads. They meet here rather than in the view: the same note can
 * be related to two symbols, and its row should appear once with both names on
 * it. Kept import-free of React so the merge is tested as a pure function.
 */
import type { VaultRelatedNote } from './api';

/** One row of the related-notes widget. */
export interface RelatedNote {
  path: string;
  title: string;
  /** The note's own kind from frontmatter, when it names one. */
  type: string | null;
  updated: string | null;
  /** Every selected symbol whose answer named this note. */
  symbols: string[];
}

export interface RelatedGroup {
  symbol: string;
  items: readonly VaultRelatedNote[];
}

/** The pieces of a React Query result the board needs to summarise a read. */
export interface RelatedQuerySnapshot {
  isPending: boolean;
  isError: boolean;
  isSuccess: boolean;
  error: unknown;
}

export interface RelatedQuerySummary {
  loading: boolean;
  error: Error | null;
  /** At least one query failed while another one answered. */
  partialError: boolean;
}

/**
 * What a set of per-symbol queries currently says.
 *
 * `every(isError)` hid the useful half of a partial answer: one symbol failing
 * made the failed query contribute `[]`, so the card showed "nothing related"
 * with no way to retry while the other symbol's notes were already on screen.
 * The load state wins while any query is still pending, and a failure is
 * reported alongside whatever succeeded.
 */
export function summarizeRelatedQueries(
  results: readonly RelatedQuerySnapshot[],
): RelatedQuerySummary {
  const failed = results.filter((result) => result.isError);
  return {
    loading: results.some((result) => result.isPending),
    error: failed.length > 0 ? ((failed[0]?.error as Error | undefined) ?? null) : null,
    partialError: failed.length > 0 && results.some((result) => result.isSuccess),
  };
}

function updatedMs(updated: string | null): number {
  if (!updated) return 0;
  const ms = Date.parse(updated);
  return Number.isFinite(ms) ? ms : 0;
}

function titleOf(item: VaultRelatedNote): string {
  const title = typeof item.title === 'string' ? item.title.trim() : '';
  if (title) return title;
  const name = item.path.split('/').pop() ?? item.path;
  return name.replace(/\.md$/i, '');
}

/**
 * One row per note path, newest first, at most `limit`.
 *
 * A note two symbols relate to keeps both names, so the row says why it is
 * here. A note whose mtime could not be read sorts last rather than first.
 */
export function mergeRelatedNotes(groups: readonly RelatedGroup[], limit: number): RelatedNote[] {
  const byPath = new Map<string, RelatedNote>();
  for (const group of groups) {
    for (const item of group.items) {
      const path = String(item.path ?? '').replace(/^\/+/, '');
      if (!path) continue;
      const existing = byPath.get(path);
      if (existing) {
        if (!existing.symbols.includes(group.symbol)) existing.symbols.push(group.symbol);
        continue;
      }
      byPath.set(path, {
        path,
        title: titleOf(item),
        type: typeof item.type === 'string' && item.type ? item.type : null,
        updated: typeof item.updated === 'string' && item.updated ? item.updated : null,
        symbols: [group.symbol],
      });
    }
  }
  return Array.from(byPath.values())
    .sort((a, b) => updatedMs(b.updated) - updatedMs(a.updated))
    .slice(0, Math.max(0, limit));
}
