/**
 * The vault's flat listing turned into the tree the reader draws, plus the two
 * small readings a note needs (which glyph it gets, where an attachment is).
 *
 * The server lists a directory and every note under it with a `/`-joined path.
 * That is enough to draw the whole tree at once — a folder is implied by the
 * paths inside it, so no folder needs a request of its own — and the shape is
 * what makes this testable without a DOM.
 */
import type { VaultFrontmatter, VaultNote } from './api';

export interface VaultNode {
  /** Last path segment: what the row shows. */
  name: string;
  /** Vault-relative path; the key a note is opened by. */
  path: string;
  kind: 'dir' | 'file';
  children: VaultNode[];
  /** The note's first heading as the server read it; a folder's name. */
  title?: string;
  frontmatter?: VaultFrontmatter | null;
  updated?: string | null;
}

/** Which glyph a row draws. Resolved here so it can be tested without icons. */
export type VaultGlyph = 'folder' | 'entity' | 'stock' | 'index' | 'note';

/**
 * A note's glyph, from its own frontmatter first: the vault's agent writes
 * `type: entity` and `symbols:` on the notes those describe, and a stock note
 * is worth telling apart at a glance in a list of forty.
 */
export function vaultGlyph(
  kind: VaultNode['kind'],
  frontmatter: VaultFrontmatter | null | undefined,
  path: string,
): VaultGlyph {
  if (kind === 'dir') return 'folder';
  const type = typeof frontmatter?.type === 'string' ? frontmatter.type.toLowerCase() : '';
  if (type === 'entity' || type === 'stock' || type === 'company') return 'entity';
  if (type === 'index' || type === 'moc' || type === 'hub') return 'index';
  if (Array.isArray(frontmatter?.symbols) && frontmatter.symbols.length > 0) return 'stock';
  return /(^|\/)(readme|index)\.md$/i.test(path) ? 'index' : 'note';
}

/** Folders before notes, then by name — stable, and not locale-dependent. */
function compareNodes(a: VaultNode, b: VaultNode): number {
  if (a.kind !== b.kind) return a.kind === 'dir' ? -1 : 1;
  return a.name < b.name ? -1 : a.name > b.name ? 1 : 0;
}

function sortTree(nodes: VaultNode[]): void {
  nodes.sort(compareNodes);
  for (const node of nodes) if (node.children.length) sortTree(node.children);
}

/**
 * Build the tree from a flat listing.
 *
 * Folders may arrive as their own `kind: 'dir'` row or only be implied by a
 * nested path (`a/b.md` with no `a` row), and a listing may name the same folder
 * twice across pages; both cases land on one node, created on first mention.
 */
export function buildVaultTree(rows: readonly VaultNote[]): VaultNode[] {
  const roots: VaultNode[] = [];
  const nodes = new Map<string, VaultNode>();

  const ensureFolder = (path: string): VaultNode => {
    const existing = nodes.get(path);
    if (existing) return existing;
    const name = path.split('/').pop() ?? path;
    const parentPath = path.includes('/') ? path.slice(0, path.lastIndexOf('/')) : '';
    const folder: VaultNode = { name, path, kind: 'dir', children: [], title: name };
    nodes.set(path, folder);
    (parentPath ? ensureFolder(parentPath).children : roots).push(folder);
    return folder;
  };

  for (const row of rows) {
    const path = row.path.replace(/^\/+|\/+$/g, '');
    if (!path) continue;
    if (row.kind === 'dir') {
      ensureFolder(path);
      continue;
    }
    const name = path.split('/').pop() ?? path;
    const parentPath = path.includes('/') ? path.slice(0, path.lastIndexOf('/')) : '';
    const file: VaultNode = {
      name,
      path,
      kind: 'file',
      children: [],
      title: row.title || (row.frontmatter?.title as string | undefined) || name.replace(/\.md$/i, ''),
      frontmatter: row.frontmatter ?? null,
      updated: row.updated ?? null,
    };
    nodes.set(path, file);
    (parentPath ? ensureFolder(parentPath).children : roots).push(file);
  }

  sortTree(roots);
  return roots;
}

/** Every note in the tree, depth-first — what search looks titles up in. */
export function flattenNotes(nodes: readonly VaultNode[]): VaultNode[] {
  const out: VaultNode[] = [];
  const walk = (list: readonly VaultNode[]) => {
    for (const node of list) {
      if (node.kind === 'file') out.push(node);
      else walk(node.children);
    }
  };
  walk(nodes);
  return out;
}

/** The note at `path`, or undefined when the vault no longer holds it. */
export function findNote(nodes: readonly VaultNode[], path: string): VaultNode | undefined {
  const walk = (list: readonly VaultNode[]): VaultNode | undefined => {
    for (const node of list) {
      if (node.path === path && node.kind === 'file') return node;
      const found = node.kind === 'dir' ? walk(node.children) : undefined;
      if (found) return found;
    }
    return undefined;
  };
  return walk(nodes);
}

/** Decode a markdown destination once — the same reading the download query gets. */
export function decodeVaultDestination(target: string): string {
  try {
    return decodeURIComponent(target);
  } catch {
    // A lone `%` is a valid filename character, not a broken escape.
    return target;
  }
}

/**
 * A vault-relative path, or `null` when the destination cannot name one.
 *
 * The download route joins the path under `knowledge/` and rejects traversal
 * itself, so this is the client-side half of the same rule: no absolute path,
 * no Windows drive, no backslash, and no `.`/`..` segment. Empty segments are
 * folded (`a//b` is `a/b`), which is how the route reads them too. A URL scheme
 * (`https:`, `data:`) is not a vault path; an external image is not fetched
 * through this authed route.
 */
export function cleanVaultPath(raw: string): string | null {
  if (!raw || raw.includes('\0') || raw.includes('\\')) return null;
  // `C:` (drive) and `https:` / `data:` (schemes) are absolute in the wrong way.
  if (/^[A-Za-z][A-Za-z0-9+.-]*:/.test(raw)) return null;
  const segments: string[] = [];
  for (const segment of raw.split('/')) {
    if (!segment || segment === '.') continue;
    if (segment === '..') return null;
    segments.push(segment);
  }
  if (segments.length === 0) return null;
  return segments.join('/');
}

/**
 * Where an attachment named by `![[target]]` may be.
 *
 * Obsidian resolves a bare name against the note's own folder first and the
 * vault root second, so both are candidates, nearest first; a leading `/` means
 * the vault root and only that. A markdown destination is percent-encoded
 * (`assets/chart%20one.png`), and the download route decodes its query once —
 * so the destination is decoded here once too, before candidates are built.
 * The caller fetches them in order and keeps the first that answers.
 */
export function resolveAttachmentCandidates(notePath: string, target: string): string[] {
  const decoded = decodeVaultDestination(target.trim());
  const rootRelative = decoded.startsWith('/');
  const clean = cleanVaultPath(decoded.replace(/^\/+/, ''));
  if (!clean) return [];
  if (rootRelative || !notePath.includes('/')) return [clean];
  const folder = notePath.slice(0, notePath.lastIndexOf('/'));
  const near = `${folder}/${clean}`;
  return near === clean ? [clean] : [near, clean];
}

/**
 * The session cache key for one attachment request.
 *
 * It contains the whole ordered candidate list, not just the first entry:
 * `reports/note.md`'s `chart.png` may fall back to `chart.png` at the root,
 * while an explicit `/reports/chart.png` may not. Those two requests must not
 * share a cached blob even though they start with the same candidate.
 */
export function attachmentCacheKey(
  workspaceId: string | null | undefined,
  candidates: readonly string[],
): string {
  if (!workspaceId) return '';
  return JSON.stringify([workspaceId, ...candidates]);
}

/**
 * A note's frontmatter block split off its body.
 *
 * The reader draws the properties itself (its own strip, the way Obsidian does)
 * rather than as a `---` paragraph at the top of the prose. The same delimiters
 * the server recognises: the first line is exactly `---`, and the block ends at
 * the next line that is exactly `---`; no closing delimiter means no block.
 */
export function splitFrontmatter(text: string): { block: string | null; body: string } {
  const lines = text.split('\n');
  if (lines[0]?.trim() !== '---') return { block: null, body: text };
  for (let i = 1; i < lines.length; i += 1) {
    if (lines[i].trim() === '---') {
      return {
        block: lines.slice(1, i).join('\n'),
        body: lines.slice(i + 1).join('\n').replace(/^\n+/, ''),
      };
    }
  }
  return { block: null, body: text };
}
