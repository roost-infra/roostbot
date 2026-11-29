// @vitest-environment node
import { describe, expect, it } from 'vitest';
import {
  attachmentCacheKey,
  buildVaultTree,
  cleanVaultPath,
  decodeVaultDestination,
  findNote,
  flattenNotes,
  resolveAttachmentCandidates,
  splitFrontmatter,
  vaultGlyph,
} from '../utils/vaultTree';
import { splitWikilinks } from '../utils/wikilink';
import type { VaultNote } from '../utils/api';

function file(path: string, extra: Partial<VaultNote> = {}): VaultNote {
  return { path, kind: 'file', title: path, ...extra };
}

function dir(path: string): VaultNote {
  return { path, kind: 'dir' };
}

describe('buildVaultTree', () => {
  it('implies the folders a nested note lives in', () => {
    const tree = buildVaultTree([file('entities/600519.md')]);
    expect(tree).toHaveLength(1);
    expect(tree[0]).toMatchObject({ name: 'entities', path: 'entities', kind: 'dir' });
    expect(tree[0].children.map((child) => child.name)).toEqual(['600519.md']);
  });

  it('keeps one node per folder when the listing names it and its notes do too', () => {
    const tree = buildVaultTree([dir('entities'), file('entities/a.md'), file('entities/b.md')]);
    expect(tree).toHaveLength(1);
    expect(tree[0].children.map((child) => child.name)).toEqual(['a.md', 'b.md']);
  });

  it('sorts folders before notes, then by name', () => {
    const tree = buildVaultTree([file('z.md'), file('a.md'), dir('m'), file('b.md')]);
    expect(tree.map((node) => node.name)).toEqual(['m', 'a.md', 'b.md', 'z.md']);
  });

  it('carries frontmatter and mtime onto the note', () => {
    const tree = buildVaultTree([
      file('entities/茅台.md', { frontmatter: { type: 'entity', symbols: ['600519.SH'] }, updated: '2026-11-28T15:04:05.123Z' }),
    ]);
    const note = findNote(tree, 'entities/茅台.md');
    expect(note?.frontmatter).toMatchObject({ type: 'entity' });
    expect(note?.updated).toBe('2026-11-28T15:04:05.123Z');
  });

  it('ignores an empty path instead of making a nameless row', () => {
    expect(buildVaultTree([file(''), dir('/')])).toEqual([]);
  });
});

describe('flattenNotes', () => {
  it('lists every note depth-first and no folders', () => {
    const tree = buildVaultTree([file('a.md'), file('x/b.md'), dir('x/y'), file('x/y/c.md')]);
    // Depth-first in the tree's own order: folders sort before notes, so the
    // nested folder's note comes before the loose note beside it.
    expect(flattenNotes(tree).map((note) => note.path)).toEqual(['x/y/c.md', 'x/b.md', 'a.md']);
  });
});

describe('vaultGlyph', () => {
  it('is a folder for folders', () => {
    expect(vaultGlyph('dir', null, 'x')).toBe('folder');
  });

  it('reads the note type first', () => {
    expect(vaultGlyph('file', { type: 'entity' }, 'a.md')).toBe('entity');
    expect(vaultGlyph('file', { type: 'index' }, 'a.md')).toBe('index');
  });

  it('treats a note carrying symbols as a stock note', () => {
    expect(vaultGlyph('file', { symbols: ['600519.SH'] }, 'a.md')).toBe('stock');
  });

  it('is a plain note otherwise, and an index for a README', () => {
    expect(vaultGlyph('file', null, 'a.md')).toBe('note');
    expect(vaultGlyph('file', null, 'README.md')).toBe('index');
  });
});

describe('decodeVaultDestination', () => {
  it('decodes a destination once, as the download query does', () => {
    expect(decodeVaultDestination('assets/chart%20one.png')).toBe('assets/chart one.png');
  });

  it('keeps a literal percent when it is not an escape', () => {
    expect(decodeVaultDestination('assets/100%.png')).toBe('assets/100%.png');
  });
});

describe('cleanVaultPath', () => {
  it('folds empty and dot segments', () => {
    expect(cleanVaultPath('a//b/./c.png')).toBe('a/b/c.png');
  });

  it('rejects traversal, absolute, backslash and URL-shaped paths', () => {
    expect(cleanVaultPath('../secret.md')).toBeNull();
    expect(cleanVaultPath('a/../../secret.md')).toBeNull();
    expect(cleanVaultPath('C:/secret.md')).toBeNull();
    expect(cleanVaultPath('assets\\chart.png')).toBeNull();
    expect(cleanVaultPath('https://example.com/chart.png')).toBeNull();
    expect(cleanVaultPath('data:image/png;base64,xxx')).toBeNull();
    expect(cleanVaultPath('')).toBeNull();
  });
});

describe('resolveAttachmentCandidates', () => {
  it('tries the note folder first, then the vault root', () => {
    expect(resolveAttachmentCandidates('entities/茅台.md', 'assets/chart.png')).toEqual([
      'entities/assets/chart.png',
      'assets/chart.png',
    ]);
  });

  it('reads a leading slash as the vault root only', () => {
    expect(resolveAttachmentCandidates('entities/茅台.md', '/assets/chart.png')).toEqual(['assets/chart.png']);
  });

  it('decodes a markdown destination before building candidates', () => {
    expect(resolveAttachmentCandidates('entities/a.md', 'assets/chart%20one.png')).toEqual([
      'entities/assets/chart one.png',
      'assets/chart one.png',
    ]);
  });

  it('treats an encoded leading slash as the root marker too', () => {
    expect(resolveAttachmentCandidates('entities/a.md', '%2Fassets/chart.png')).toEqual(['assets/chart.png']);
  });

  it('drops a destination that would climb out of the vault', () => {
    expect(resolveAttachmentCandidates('entities/a.md', '../../etc/passwd')).toEqual([]);
    expect(resolveAttachmentCandidates('entities/a.md', 'assets/%2E%2E/%2E%2E/etc/passwd')).toEqual([]);
  });

  it('resolves a root-relative wiki image token as the vault root only', () => {
    const rootToken = splitWikilinks('![[/assets/chart.png]]')[0];
    expect(rootToken).toMatchObject({ kind: 'image', target: '/assets/chart.png' });
    if (rootToken?.kind !== 'image') throw new Error('expected an image token');
    expect(resolveAttachmentCandidates('entities/a.md', rootToken.target)).toEqual(['assets/chart.png']);

    const relativeToken = splitWikilinks('![[assets/chart.png]]')[0];
    if (relativeToken?.kind !== 'image') throw new Error('expected an image token');
    expect(resolveAttachmentCandidates('entities/a.md', relativeToken.target)).toEqual([
      'entities/assets/chart.png',
      'assets/chart.png',
    ]);
  });

  it('has one candidate for a note at the root', () => {
    expect(resolveAttachmentCandidates('a.md', 'chart.png')).toEqual(['chart.png']);
  });
});

describe('attachmentCacheKey', () => {
  it('includes the whole ordered candidate list, not just its first entry', () => {
    expect(attachmentCacheKey('ws', ['reports/chart.png', 'chart.png'])).not.toBe(
      attachmentCacheKey('ws', ['reports/chart.png']),
    );
    expect(attachmentCacheKey('ws', ['reports/chart.png', 'chart.png'])).toBe(
      attachmentCacheKey('ws', ['reports/chart.png', 'chart.png']),
    );
    expect(attachmentCacheKey(null, ['a.png'])).toBe('');
  });

  it('keeps the same-first-candidate fallback request and root request apart', () => {
    const fallback = resolveAttachmentCandidates('reports/note.md', 'chart.png');
    const rootOnly = resolveAttachmentCandidates('reports/note.md', '/reports/chart.png');
    expect(fallback[0]).toBe(rootOnly[0]);
    expect(attachmentCacheKey('ws', fallback)).not.toBe(attachmentCacheKey('ws', rootOnly));
  });
});

describe('splitFrontmatter', () => {
  it('splits a closed block off the body', () => {
    const { block, body } = splitFrontmatter('---\ntype: entity\ntags: [白酒]\n---\n\n# 贵州茅台\n正文');
    expect(block).toBe('type: entity\ntags: [白酒]');
    expect(body).toBe('# 贵州茅台\n正文');
  });

  it('leaves a note with no block alone', () => {
    expect(splitFrontmatter('# 标题\n正文')).toEqual({ block: null, body: '# 标题\n正文' });
  });

  it('leaves an unclosed block in the body rather than eating the note', () => {
    const text = '---\ntype: entity\n# 标题';
    expect(splitFrontmatter(text)).toEqual({ block: null, body: text });
  });
});
