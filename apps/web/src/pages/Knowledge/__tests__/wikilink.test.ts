// @vitest-environment node
import { describe, expect, it } from 'vitest';
import remarkWikiLinks, {
  normalizeWikiTarget,
  splitWikilinks,
  wikiDisplayName,
} from '../utils/wikilink';

describe('normalizeWikiTarget', () => {
  it('adds .md to a link that leaves the extension off', () => {
    expect(normalizeWikiTarget('entities/600519')).toBe('entities/600519.md');
    expect(normalizeWikiTarget('guide')).toBe('guide.md');
  });

  it('keeps an extension the target already has', () => {
    expect(normalizeWikiTarget('entities/600519.md')).toBe('entities/600519.md');
    expect(normalizeWikiTarget('assets/chart.png')).toBe('assets/chart.png');
  });

  it('drops a heading, which the reader cannot scroll to yet', () => {
    expect(normalizeWikiTarget('entities/600519#财务')).toBe('entities/600519.md');
  });

  it('strips a leading slash from a note link', () => {
    expect(normalizeWikiTarget('/entities/a')).toBe('entities/a.md');
  });

  it('keeps a leading slash on an image, where it means "vault root only"', () => {
    expect(normalizeWikiTarget('/assets/chart.png', 'image')).toBe('/assets/chart.png');
    expect(normalizeWikiTarget('/chart', 'image')).toBe('/chart.md');
    expect(normalizeWikiTarget('assets/chart.png', 'image')).toBe('assets/chart.png');
  });

  it('is empty for an empty target', () => {
    expect(normalizeWikiTarget('  ')).toBe('');
  });
});

describe('wikiDisplayName', () => {
  it('is the note name without the extension', () => {
    expect(wikiDisplayName('entities/600519-贵州茅台.md')).toBe('600519-贵州茅台');
  });
});

describe('splitWikilinks', () => {
  it('turns a link and its alias into one token', () => {
    expect(splitWikilinks('见 [[entities/茅台|贵州茅台]] 一页')).toEqual([
      { kind: 'text', value: '见 ' },
      { kind: 'link', target: 'entities/茅台.md', label: '贵州茅台' },
      { kind: 'text', value: ' 一页' },
    ]);
  });

  it('labels a bare link with the note name', () => {
    expect(splitWikilinks('[[entities/600519-贵州茅台]]')).toEqual([
      { kind: 'link', target: 'entities/600519-贵州茅台.md', label: '600519-贵州茅台' },
    ]);
  });

  it('reads ![[…]] as an image', () => {
    expect(splitWikilinks('![[assets/chart.png]]')).toEqual([
      { kind: 'image', target: 'assets/chart.png', alt: 'chart.png' },
    ]);
  });

  it('keeps the root marker on a root-relative image but not on a note link', () => {
    expect(splitWikilinks('![[/assets/chart.png]]')).toEqual([
      { kind: 'image', target: '/assets/chart.png', alt: 'chart.png' },
    ]);
    expect(splitWikilinks('[[/entities/a]]')).toEqual([
      { kind: 'link', target: 'entities/a.md', label: 'a' },
    ]);
  });

  it('leaves text with no wiki link as one token', () => {
    expect(splitWikilinks('普通一段话')).toEqual([{ kind: 'text', value: '普通一段话' }]);
  });

  it('leaves a broken or empty link as text', () => {
    expect(splitWikilinks('[[ ]] 和 [[未闭合')).toEqual([{ kind: 'text', value: '[[ ]] 和 [[未闭合' }]);
  });
});

/** The plugin only reads `children`; a hand-built tree is the whole input. */
type Node = { type: string; value?: string; url?: string; alt?: string | null; children?: Node[] };

function runPlugin(source: string, href?: (target: string) => string): Node {
  const tree: Node = {
    type: 'root',
    children: [{ type: 'paragraph', children: [{ type: 'text', value: source }] }],
  };
  const plugin = remarkWikiLinks(href ? { href } : {}) as unknown as (input: Node) => void;
  plugin(tree);
  return tree;
}

describe('remarkWikiLinks', () => {
  it('rewrites a wiki link into a link node at the app path', () => {
    const tree = runPlugin('见 [[entities/茅台|贵州茅台]]');
    expect(tree.children?.[0].children).toEqual([
      { type: 'text', value: '见 ' },
      {
        type: 'link',
        url: '/knowledge?note=entities%2F%E8%8C%85%E5%8F%B0.md',
        children: [{ type: 'text', value: '贵州茅台' }],
      },
    ]);
  });

  it('rewrites an embed into an image node the page resolves', () => {
    const tree = runPlugin('![[assets/chart.png]]');
    expect(tree.children?.[0].children).toEqual([
      { type: 'image', url: 'assets/chart.png', alt: 'chart.png', title: null },
    ]);
  });

  it("keeps a root-relative embed's slash in the image URL", () => {
    const tree = runPlugin('![[/assets/chart.png]]');
    expect(tree.children?.[0].children).toEqual([
      { type: 'image', url: '/assets/chart.png', alt: 'chart.png', title: null },
    ]);
  });

  it('takes a caller’s href when one is given', () => {
    const tree = runPlugin('[[a]]', (target) => `/elsewhere/${target}`);
    expect(tree.children?.[0].children?.[0]).toMatchObject({ url: '/elsewhere/a.md' });
  });

  it('does not touch code, which is not prose', () => {
    const tree: Node = {
      type: 'root',
      children: [
        { type: 'code', value: '[[a]]' },
        { type: 'paragraph', children: [{ type: 'text', value: '[[a]]' }] },
      ],
    };
    (remarkWikiLinks() as unknown as (input: Node) => void)(tree);
    expect(tree.children?.[0]).toMatchObject({ type: 'code', value: '[[a]]' });
    expect(tree.children?.[1].children?.[0]).toMatchObject({ type: 'link' });
  });
});
