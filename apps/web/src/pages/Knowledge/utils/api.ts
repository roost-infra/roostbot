/**
 * The knowledge vault's read-only endpoints, as this page group uses them.
 *
 * Everything here is the *home* workspace's `knowledge/` directory: the
 * `/api/v1/knowledge/*` contract has no `workspace_id` because it means "my
 * vault" (see `crates/roostbot-api/src/routes/knowledge.rs`). Reading a note's
 * bytes and fetching an attachment therefore needs Home's id, which the caller
 * takes from `useHomeWorkspaceId()`.
 *
 * P0 is read-only by design (docs/adr/0020): writing stays in the conversation,
 * where the agent titles and links the note as it writes it.
 */
import { api } from '@/api/client';

/**
 * How deep the tree is listed. The server's own cap is 5 (`MAX_DEPTH`), and the
 * vault is a shallow tree, so one request returns the whole thing — the tree
 * component builds folders from the paths rather than listing them one by one.
 */
export const VAULT_DEPTH = 5;

/** `frontmatter` as the server parsed it, or `null` when the block is bad YAML. */
export interface VaultFrontmatter {
  title?: string;
  type?: string;
  tags?: string[];
  symbols?: string[];
  sectors?: string[];
  [key: string]: unknown;
}

/** One row of `GET /knowledge/notes`: a note (file) or a folder. */
export interface VaultNote {
  path: string;
  title?: string;
  kind: 'file' | 'dir';
  size?: number | null;
  updated?: string | null;
  /**
   * Absent on servers that predate the P0 extension, and `null` for a note
   * whose `---` block failed to parse; both read as "no properties".
   */
  frontmatter?: VaultFrontmatter | null;
}

export interface VaultListing {
  root: string;
  path: string;
  notes: VaultNote[];
  truncated?: boolean;
}

export interface VaultNoteDetail {
  path: string;
  title: string;
  /** The note's markdown, frontmatter block and all. */
  text: string;
  tags: string[];
  truncated?: boolean;
  total_lines?: number;
}

export interface VaultSearchHit {
  path: string;
  snippet: string;
}

export interface VaultSearchResult {
  items: VaultSearchHit[];
  scanned?: number;
  truncated?: boolean;
}

/** A note path as one URL path segment (`a/b c.md` → `a/b%20c.md`). */
export function vaultPathParam(path: string): string {
  return path
    .split('/')
    .filter(Boolean)
    .map(encodeURIComponent)
    .join('/');
}

export async function listVaultNotes(): Promise<VaultListing> {
  const { data } = await api.get<VaultListing>('/api/v1/knowledge/notes', {
    params: { depth: VAULT_DEPTH },
  });
  return data;
}

export async function readVaultNote(path: string): Promise<VaultNoteDetail> {
  const { data } = await api.get<VaultNoteDetail>(`/api/v1/knowledge/notes/${vaultPathParam(path)}`);
  return data;
}

export async function searchVault(q: string, limit = 30, signal?: AbortSignal): Promise<VaultSearchResult> {
  const { data } = await api.get<VaultSearchResult>('/api/v1/knowledge/search', {
    params: { q, limit },
    // React Query aborts the replaced query when the debounced text changes;
    // the old scan should stop rather than race the new one to the palette.
    signal,
  });
  return data;
}

/** One note in a `/knowledge/related` answer (ADR 0020 §2). */
export interface VaultRelatedNote {
  path: string;
  title: string;
  type?: string | null;
  symbols?: string[];
  sectors?: string[];
  updated?: string | null;
  /** `frontmatter` in P0; `body` is reserved for P1. */
  reason?: string;
}

export interface VaultRelatedResult {
  root: string;
  query: { symbol?: string; sector?: string };
  items: VaultRelatedNote[];
  total?: number;
  scanned?: number;
  truncated?: boolean;
}

/**
 * `GET /knowledge/related` — notes whose frontmatter names this symbol/sector.
 *
 * P0 matches `frontmatter` only (the contract reserves `reason: body` for P1),
 * and the server answers one selector at a time: the related-stock widget
 * merges one answer per symbol it asks about.
 */
export async function relatedVaultNotes(
  query: { symbol: string } | { sector: string },
  limit = 20,
): Promise<VaultRelatedResult> {
  const { data } = await api.get<VaultRelatedResult>('/api/v1/knowledge/related', {
    params: { ...query, limit },
  });
  return data;
}

/**
 * An attachment's bytes as a blob URL.
 *
 * Not an `<img src="/api/v1/…">`: the route wants a Bearer token, and an image
 * element cannot send one. This is the same authed workspace download route the
 * file panel reads images through, so nothing new is exposed and no URL is
 * assembled anywhere else.
 */
export async function downloadVaultFile(workspaceId: string, path: string): Promise<string> {
  const { data } = await api.get(`/api/v1/workspaces/${workspaceId}/files/download`, {
    params: { path: `knowledge/${path}` },
    responseType: 'blob',
  });
  return URL.createObjectURL(data as Blob);
}
