// @vitest-environment node
import { describe, expect, it } from 'vitest';
import {
  buildVaultTree,
  findNote,
  flattenNotes,
  resolveAttachmentCandidates,
  splitFrontmatter,
  vaultGlyph,
} from '../utils/vaultTree';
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

  it('has one candidate for a note at the root', () => {
    expect(resolveAttachmentCandidates('a.md', 'chart.png')).toEqual(['chart.png']);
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
