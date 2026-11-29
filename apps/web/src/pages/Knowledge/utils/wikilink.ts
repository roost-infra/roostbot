/**
 * Obsidian's wiki links, as a remark plugin.
 *
 * `[[entities/600519-贵州茅台|贵州茅台]]` is how the agent writes a cross-reference
 * and `![[assets/chart.png]]` an attachment. Neither is markdown, so without a
 * transform they reach the reader as literal text.
 *
 * Written here rather than pulled from `remark-wiki-link`: the whole job is
 * splitting a text node, and the vault's spelling is narrower than that plugin's
 * (no `[[x|]]` table pipes and no alias-only links), so a dependency would buy a
 * grammar this vault does not speak. Two existing packages already disagree
 * about the syntax.
 *
 * The emitted nodes are ordinary markdown link/image nodes, so nothing
 * downstream needs to know wiki links exist: a link becomes the app's own note
 * URL and an image a vault-relative path the page's `img` renderer resolves.
 */

/** One piece of a text node that held wiki links. */
export type WikiToken =
  | { kind: 'text'; value: string }
  | { kind: 'link'; target: string; label: string }
  | { kind: 'image'; target: string; alt: string };

/** `[[target|alias]]` / `![[target]]`, no nested brackets, single line. */
const WIKILINK = /(!?)\[\[([^[\]\n]+?)\]\]/g;

/** Note paths the tree hands us carry `.md`; a wiki link usually leaves it off. */
const MARKDOWN_EXTENSION = /\.(md|markdown)$/i;

/**
 * A wiki link's target as a path in the vault.
 *
 * Drops a `#heading` (the reader has nothing to scroll to yet, and a link to
 * the note is what the reader can act on), and adds `.md` when the last segment
 * has no extension of its own — `[[x]]` and `[[x.md]]` name the same note, while
 * `[[chart.png]]` must not become `chart.png.md`.
 *
 * A leading `/` means "the vault root". A note link is already an exact
 * vault-relative path, so the slash carries no meaning there and is stripped.
 * An image keeps it: `![[/assets/chart.png]]` and `![[assets/chart.png]]` are
 * different requests inside `entities/a.md` (root only vs. note folder first),
 * and the image resolver needs to see which one the note wrote.
 */
export type WikiTargetKind = 'link' | 'image';

export function normalizeWikiTarget(raw: string, kind: WikiTargetKind = 'link'): string {
  const withoutHeading = raw.split('#')[0] ?? '';
  const rawTrimmed = withoutHeading.trim();
  const rootRelative = kind === 'image' && rawTrimmed.startsWith('/');
  const trimmed = rawTrimmed.replace(/^\/+/, '');
  if (!trimmed) return '';
  const last = trimmed.split('/').pop() ?? trimmed;
  const target = last.includes('.') ? trimmed : `${trimmed}.md`;
  return rootRelative ? `/${target}` : target;
}

/** What a wiki link reads as with no alias: the note's name, not its path. */
export function wikiDisplayName(target: string): string {
  const base = target.split('/').pop() ?? target;
  return base.replace(MARKDOWN_EXTENSION, '');
}

/** The in-app URL a note opens at (the page reads `?note=`). */
export function vaultNoteHref(target: string): string {
  return `/knowledge?note=${encodeURIComponent(target)}`;
}

export function vaultImageSrc(target: string): string {
  return target;
}

/** Split a text node into the text it keeps and the links and images it holds. */
export function splitWikilinks(text: string): WikiToken[] {
  const tokens: WikiToken[] = [];
  let cursor = 0;
  WIKILINK.lastIndex = 0;
  for (const match of text.matchAll(WIKILINK)) {
    const start = match.index ?? 0;
    const [whole, bang, inner] = match;
    const [rawTarget, alias] = splitAlias(inner ?? '');
    const target = normalizeWikiTarget(rawTarget, bang ? 'image' : 'link');
    if (!target) continue;
    if (start > cursor) tokens.push({ kind: 'text', value: text.slice(cursor, start) });
    const label = alias || wikiDisplayName(target);
    if (bang) tokens.push({ kind: 'image', target, alt: label });
    else tokens.push({ kind: 'link', target, label });
    cursor = start + whole.length;
  }
  if (cursor < text.length) tokens.push({ kind: 'text', value: text.slice(cursor) });
  return tokens;
}

/** `target|alias` — the alias may itself be empty. */
function splitAlias(inner: string): [string, string] {
  const bar = inner.indexOf('|');
  if (bar < 0) return [inner, ''];
  return [inner.slice(0, bar), inner.slice(bar + 1).trim()];
}

/** The bits of mdast this plugin reads and writes; no `@types/mdast` needed. */
interface MdNode {
  type: string;
  value?: string;
  url?: string;
  alt?: string | null;
  title?: string | null;
  children?: MdNode[];
}

export interface WikiLinkOptions {
  /** Where a link to `target` points; the app path by default. */
  href?: (target: string) => string;
  /** What an embedded `![[…]]` image is given as its `src`. */
  imageSrc?: (target: string) => string;
}

/**
 * Nodes whose children are not markdown prose: code, raw HTML, and existing
 * links (whose text is already a label, and where a nested link is invalid).
 */
const OPAQUE = new Set(['code', 'inlineCode', 'html', 'link', 'image', 'definition', 'yaml', 'math', 'inlineMath']);

function rewrite(node: MdNode, options: Required<WikiLinkOptions>): void {
  const children = node.children;
  if (!children || OPAQUE.has(node.type)) return;
  const next: MdNode[] = [];
  for (const child of children) {
    if (child.type === 'text' && child.value?.includes('[[')) {
      const tokens = splitWikilinks(child.value);
      if (tokens.some((token) => token.kind !== 'text')) {
        for (const token of tokens) {
          if (token.kind === 'text') next.push({ type: 'text', value: token.value });
          else if (token.kind === 'link') {
            next.push({
              type: 'link',
              url: options.href(token.target),
              children: [{ type: 'text', value: token.label }],
            });
          } else {
            next.push({
              type: 'image',
              url: options.imageSrc(token.target),
              alt: token.alt,
              title: null,
            });
          }
        }
        continue;
      }
    }
    rewrite(child, options);
    next.push(child);
  }
  node.children = next;
}

/** remark plugin: rewrite `[[…]]` and `![[…]]` in every prose text node. */
export default function remarkWikiLinks(options: WikiLinkOptions = {}) {
  const resolved: Required<WikiLinkOptions> = {
    href: options.href ?? vaultNoteHref,
    imageSrc: options.imageSrc ?? vaultImageSrc,
  };
  return (tree: MdNode): void => {
    rewrite(tree, resolved);
  };
}
