// @vitest-environment node
import { describe, expect, it } from 'vitest';
import { mergeRelatedNotes } from '../utils/related';
import type { VaultRelatedNote } from '../utils/api';

function note(over: Partial<VaultRelatedNote> = {}): VaultRelatedNote {
  return { path: 'entities/600519.md', title: '贵州茅台', updated: '2026-11-28T10:00:00Z', ...over };
}

describe('mergeRelatedNotes', () => {
  it('keeps one row per path and remembers every symbol that named it', () => {
    const merged = mergeRelatedNotes(
      [
        { symbol: '600519.SH', items: [note()] },
        { symbol: '000858.SZ', items: [note()] },
      ],
      10,
    );
    expect(merged).toHaveLength(1);
    expect(merged[0].symbols).toEqual(['600519.SH', '000858.SZ']);
  });

  it('sorts newest first and puts a note without an mtime last', () => {
    const merged = mergeRelatedNotes(
      [
        {
          symbol: '600519.SH',
          items: [
            note({ path: 'a.md', updated: '2026-11-27T10:00:00Z' }),
            note({ path: 'b.md', updated: null }),
            note({ path: 'c.md', updated: '2026-11-29T10:00:00Z' }),
          ],
        },
      ],
      10,
    );
    expect(merged.map((row) => row.path)).toEqual(['c.md', 'a.md', 'b.md']);
  });

  it('honours the limit and drops empty paths', () => {
    const merged = mergeRelatedNotes(
      [
        {
          symbol: '600519.SH',
          items: [
            note({ path: 'a.md', updated: '2026-11-29T10:00:00Z' }),
            note({ path: 'b.md', updated: '2026-11-28T10:00:00Z' }),
            note({ path: '', updated: '2026-11-27T10:00:00Z' }),
          ],
        },
      ],
      1,
    );
    expect(merged.map((row) => row.path)).toEqual(['a.md']);
  });

  it('falls back to the file name when the title is empty', () => {
    const merged = mergeRelatedNotes(
      [{ symbol: '600519.SH', items: [note({ path: 'entities/x.md', title: '' })] }],
      10,
    );
    expect(merged[0].title).toBe('x');
  });
});
