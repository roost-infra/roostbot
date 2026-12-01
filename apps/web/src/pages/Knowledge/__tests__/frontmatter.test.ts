import { describe, expect, it } from 'vitest';

import { frontmatterIssues, parseFrontmatter } from '../utils/frontmatter';

describe('editor frontmatter checks', () => {
  it('reads inline and block lists from the narrow subset', () => {
    const parsed = parseFrontmatter(
      '---\ntitle: 贵州茅台\ntype: entity\nsymbols: [600519.SH, "000858.SZ"]\ntags:\n  - 消费\n  - 护城河\n---\n\n正文',
    );
    expect(parsed.hasBlock).toBe(true);
    expect(parsed.fields.title).toBe('贵州茅台');
    expect(parsed.fields.symbols).toEqual(['600519.SH', '000858.SZ']);
    expect(parsed.fields.tags).toEqual(['消费', '护城河']);
  });

  it('warns about a missing block and an unclosed one', () => {
    expect(frontmatterIssues('just prose')).toEqual([{ code: 'missing', field: 'frontmatter' }]);
    expect(frontmatterIssues('---\ntype: note\n\nno closer')).toEqual([
      { code: 'unclosed', field: 'frontmatter' },
    ]);
  });

  it('requires symbols on an entity and sectors on a sector', () => {
    expect(frontmatterIssues('---\ntype: entity\n---\n')).toContainEqual({
      code: 'entityMissingSymbols',
      field: 'symbols',
    });
    expect(frontmatterIssues('---\ntype: sector\n---\n')).toContainEqual({
      code: 'sectorMissingSectors',
      field: 'sectors',
    });
  });

  it('flags an unknown type, a scalar where a list belongs and a bad date', () => {
    const issues = frontmatterIssues(
      '---\ntype: mystery\nsymbols: 600519.SH\nconfidence: sometimes\nupdated: 28/11/2026\n---\n',
    );
    expect(issues.map((issue) => issue.code)).toEqual(
      expect.arrayContaining(['typeUnknown', 'listExpected', 'badConfidence', 'badDate']),
    );
  });
});
