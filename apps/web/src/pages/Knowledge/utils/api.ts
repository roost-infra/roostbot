/**
 * The knowledge vault's endpoints, as this page group uses them.
 *
 * Everything here is the *home* workspace's `knowledge/` directory: the
 * `/api/v1/knowledge/*` contract has no `workspace_id` because it means "my
 * vault" (see `crates/roostbot-api/src/routes/knowledge.rs`). Reading a note's
 * bytes and fetching an attachment therefore needs Home's id, which the caller
 * takes from `useHomeWorkspaceId()`.
 *
 * P0 was read-only (docs/adr/0020). P1 adds the write side — save, rename,
 * delete — plus the derived views (`backlinks`, `graph`). The file is still the
 * only truth: the index is rebuilt on the server after each write, so the page
 * refreshes its reads rather than trusting the write's answer.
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

/** One saved version in `GET /knowledge/versions`. */
export interface VaultVersionSummary {
  path: string;
  /** sha256 of the whole note; also the version's address. */
  content_hash: string;
  title: string;
  type?: string | null;
  size_bytes?: number;
  created_at: string;
  actor?: string | null;
}

export interface VaultVersionList {
  path: string;
  versions: VaultVersionSummary[];
  total?: number;
}

/** One version's full markdown (`GET /knowledge/versions/{hash}`). */
export interface VaultVersionDetail {
  path: string;
  content_hash: string;
  title: string;
  type?: string | null;
  /** The whole note, frontmatter block and all — what a restore writes back. */
  content: string;
  text?: string;
  created_at: string;
  actor?: string | null;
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

/** `GET /knowledge/versions?path=` — the note's saved history, newest first. */
export async function readVaultVersions(path: string): Promise<VaultVersionList> {
  const { data } = await api.get<Record<string, unknown>>('/api/v1/knowledge/versions', {
    params: { path },
  });
  const rows = Array.isArray(data.versions) ? data.versions : Array.isArray(data.items) ? data.items : [];
  return {
    path: typeof data.path === 'string' ? data.path : path,
    versions: rows.filter(
      (row): row is VaultVersionSummary =>
        !!row && typeof row === 'object' && typeof (row as VaultVersionSummary).content_hash === 'string',
    ),
    total: typeof data.total === 'number' ? data.total : undefined,
  };
}

/** `GET /knowledge/versions/{hash}?path=` — read one version before restoring it. */
export async function readVaultVersion(path: string, hash: string): Promise<VaultVersionDetail> {
  const { data } = await api.get<Record<string, unknown>>(
    `/api/v1/knowledge/versions/${encodeURIComponent(hash)}`,
    { params: { path } },
  );
  const content =
    typeof data.content === 'string'
      ? data.content
      : typeof data.text === 'string'
        ? data.text
        : '';
  return {
    path: typeof data.path === 'string' ? data.path : path,
    content_hash: typeof data.content_hash === 'string' ? data.content_hash : hash,
    title: typeof data.title === 'string' ? data.title : path,
    type: typeof data.type === 'string' ? data.type : null,
    content,
    text: content,
    created_at: typeof data.created_at === 'string' ? data.created_at : '',
    actor: typeof data.actor === 'string' ? data.actor : null,
  };
}

/** `POST /knowledge/notes/restore` — write a saved version back to the file. */
export async function restoreVaultVersion(path: string, hash: string): Promise<VaultNoteDetail> {
  const { data } = await api.post<VaultNoteDetail>('/api/v1/knowledge/notes/restore', {
    path,
    content_hash: hash,
  });
  return data;
}

/**
 * `GET /knowledge/export` — the whole vault as a tar archive.
 *
 * Authenticated like every other knowledge call, so it goes through the API
 * client (a plain `<a href>` cannot send the Bearer token) and the caller
 * turns the Blob into a download.
 */
export async function exportVault(): Promise<Blob> {
  const { data } = await api.get('/api/v1/knowledge/export', { responseType: 'blob' });
  return data as Blob;
}

/**
 * Create or overwrite one note.
 *
 * The body is the note's whole markdown, frontmatter block and all — the same
 * `text` the read returns, so an edit is round-trip lossless. `content` is sent
 * alongside it because the workspace file-write contract already calls the
 * bytes `content`; the server reads whichever name its knowledge handler uses
 * and ignores the other.
 */
export async function writeVaultNote(path: string, text: string): Promise<VaultNoteDetail> {
  const { data } = await api.put<VaultNoteDetail>(`/api/v1/knowledge/notes/${vaultPathParam(path)}`, {
    text,
    content: text,
  });
  return data;
}

/** Delete one note. A 204 is the normal answer; the caller refetches the tree. */
export async function deleteVaultNote(path: string): Promise<void> {
  await api.delete(`/api/v1/knowledge/notes/${vaultPathParam(path)}`);
}

/**
 * Rename/move a note; the server rewrites every `[[…]]` that pointed at it.
 *
 * `new_path` is vault-relative and keeps the `.md` extension. As with the write
 * body, `to` is sent too so either spelling of the contract is accepted.
 */
export async function renameVaultNote(path: string, newPath: string): Promise<VaultNoteDetail> {
  const { data } = await api.post<VaultNoteDetail>(
    `/api/v1/knowledge/notes/${vaultPathParam(path)}/rename`,
    { new_path: newPath, to: newPath },
  );
  return data;
}

/** One endpoint of a backlink/outlink row. */
export interface VaultLinkRef {
  path: string;
  title?: string;
  type?: string | null;
  /** `wikilink` | `symbol` | `sector` — why the edge exists. */
  kind?: string;
}

export interface VaultBacklinks {
  path: string;
  /** Notes whose wiki links point at this note. */
  backlinks: VaultLinkRef[];
  /** Notes this note's wiki links point at. */
  outlinks: VaultLinkRef[];
  /** Tags read from the note's own frontmatter, de-duplicated. */
  tags: string[];
}

function linkRefs(value: unknown): VaultLinkRef[] {
  if (!Array.isArray(value)) return [];
  const out: VaultLinkRef[] = [];
  for (const item of value) {
    if (typeof item === 'string' && item) {
      out.push({ path: item });
      continue;
    }
    if (!item || typeof item !== 'object') continue;
    const row = item as Record<string, unknown>;
    const path = typeof row.path === 'string' ? row.path : typeof row.to === 'string' ? row.to : '';
    if (!path) continue;
    out.push({
      path,
      title: typeof row.title === 'string' ? row.title : undefined,
      type: typeof row.type === 'string' ? row.type : null,
      kind: typeof row.kind === 'string' ? row.kind : undefined,
    });
  }
  return out;
}

function stringList(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((item): item is string => typeof item === 'string' && item !== '') : [];
}

/**
 * `GET /knowledge/backlinks?path=` — the note graph around one file.
 *
 * The answer names both directions and the note's tags, so the context panel
 * needs one request. The server's keys are read leniently (`incoming`/`links`
 * are older spellings a P1 index may still use).
 */
export async function readVaultBacklinks(path: string): Promise<VaultBacklinks> {
  const { data } = await api.get<Record<string, unknown>>('/api/v1/knowledge/backlinks', {
    params: { path },
  });
  const nested = data.links && typeof data.links === 'object' ? (data.links as Record<string, unknown>) : {};
  return {
    path: typeof data.path === 'string' ? data.path : path,
    backlinks: linkRefs(data.backlinks ?? nested.backlinks ?? data.incoming),
    outlinks: linkRefs(data.outlinks ?? nested.outlinks ?? data.outgoing),
    tags: stringList(data.tags),
  };
}

/** A node in the note↔symbol↔sector graph. */
export interface VaultGraphNode {
  id: string;
  label: string;
  /** `note` | `symbol` | `sector`; older answers may only carry `type`. */
  kind?: string;
  type?: string | null;
  /** Vault-relative path, for a note node the graph can open. */
  path?: string;
}

export interface VaultGraphEdge {
  source: string;
  target: string;
  /** `wikilink` | `symbol` | `sector`. */
  kind?: string;
}

export interface VaultGraph {
  root?: string;
  nodes: VaultGraphNode[];
  edges: VaultGraphEdge[];
}

export interface VaultGraphQuery {
  symbol?: string;
  sector?: string;
  depth?: number;
}

function graphNodes(value: unknown): VaultGraphNode[] {
  if (!Array.isArray(value)) return [];
  const out: VaultGraphNode[] = [];
  for (const item of value) {
    if (!item || typeof item !== 'object') continue;
    const row = item as Record<string, unknown>;
    const id = typeof row.id === 'string' ? row.id : typeof row.path === 'string' ? `note:${row.path}` : '';
    if (!id) continue;
    out.push({
      id,
      label: typeof row.label === 'string' ? row.label : typeof row.title === 'string' ? row.title : id.split(':').pop() || id,
      kind: typeof row.kind === 'string' ? row.kind : undefined,
      type: typeof row.type === 'string' ? row.type : null,
      path: typeof row.path === 'string' ? row.path : undefined,
    });
  }
  return out;
}

function graphEdges(value: unknown): VaultGraphEdge[] {
  if (!Array.isArray(value)) return [];
  const out: VaultGraphEdge[] = [];
  for (const item of value) {
    if (!item || typeof item !== 'object') continue;
    const row = item as Record<string, unknown>;
    const source = typeof row.source === 'string' ? row.source : typeof row.from === 'string' ? row.from : '';
    const target = typeof row.target === 'string' ? row.target : typeof row.to === 'string' ? row.to : '';
    if (!source || !target) continue;
    out.push({ source, target, kind: typeof row.kind === 'string' ? row.kind : undefined });
  }
  return out;
}

/** `GET /knowledge/graph?symbol=&sector=&depth=` — the derived link graph. */
export async function readVaultGraph(query: VaultGraphQuery = {}): Promise<VaultGraph> {
  const { data } = await api.get<Record<string, unknown>>('/api/v1/knowledge/graph', {
    params: {
      symbol: query.symbol || undefined,
      sector: query.sector || undefined,
      depth: query.depth,
    },
  });
  return {
    root: typeof data.root === 'string' ? data.root : undefined,
    nodes: graphNodes(data.nodes),
    edges: graphEdges(data.edges ?? data.links),
  };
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
