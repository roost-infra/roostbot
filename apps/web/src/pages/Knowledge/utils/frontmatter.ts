/**
 * The small frontmatter reader/checker the editor uses before a save.
 *
 * The vault's frontmatter is a deliberately narrow YAML subset (see
 * `knowledge_frontmatter.rs` on the server): `key: scalar`, inline arrays and
 * `- item` block arrays. This mirrors that subset so the editor can show a hint
 * as the reader types — it is not a second source of truth. The server still
 * validates and rejects; a hint here never blocks a save, because a note that
 * is merely unusual should not become unsavable.
 */

export type FrontmatterValue = string | string[];

export interface ParsedFrontmatter {
  /** False when the note has no leading `---` block at all. */
  hasBlock: boolean;
  /** The block's lines, without the delimiters; `null` when unclosed. */
  block: string | null;
  fields: Record<string, FrontmatterValue>;
  /** `unclosed` when a `---` opener has no closer. */
  error: 'unclosed' | null;
}

export type FrontmatterIssueCode =
  | 'missing'
  | 'unclosed'
  | 'typeMissing'
  | 'typeUnknown'
  | 'entityMissingSymbols'
  | 'sectorMissingSectors'
  | 'listExpected'
  | 'badConfidence'
  | 'badDate';

export interface FrontmatterIssue {
  code: FrontmatterIssueCode;
  /** The field the hint is about, for a stable React key. */
  field: string;
  /** Values the message interpolates, e.g. the unknown type. */
  value?: string;
}

const KNOWN_TYPES = new Set([
  'entity',
  'sector',
  'concept',
  'regime',
  'causal_chain',
  'daily',
  'note',
  'index',
]);

const DATE = /^\d{4}-\d{2}-\d{2}(?:[T ]\d{2}:\d{2}(?::\d{2})?(?:Z|[+-]\d{2}:?\d{2})?)?$/;

function unquote(value: string): string {
  const trimmed = value.trim();
  if (
    (trimmed.startsWith('"') && trimmed.endsWith('"')) ||
    (trimmed.startsWith("'") && trimmed.endsWith("'"))
  ) {
    return trimmed.slice(1, -1);
  }
  return trimmed;
}

/** Split an inline `[a, "b, c"]` at commas that are not inside quotes. */
function splitInlineList(raw: string): string[] {
  const inner = raw.trim().replace(/^\[/, '').replace(/\]$/, '');
  const out: string[] = [];
  let current = '';
  let quote: string | null = null;
  for (const char of inner) {
    if (quote) {
      if (char === quote) quote = null;
      else current += char;
      continue;
    }
    if (char === '"' || char === "'") {
      quote = char;
      continue;
    }
    if (char === ',') {
      out.push(unquote(current));
      current = '';
      continue;
    }
    current += char;
  }
  out.push(unquote(current));
  return out.map((item) => item.trim()).filter(Boolean);
}

/**
 * Parse a note's leading frontmatter block.
 *
 * A block array is recognised by the `- ` lines under a key whose value is
 * empty, which is exactly what the server parser accepts. A line that is
 * neither `key: value` nor a list item is skipped rather than thrown: one
 * unusual line should not hide the rest of the properties from the editor.
 */
export function parseFrontmatter(text: string): ParsedFrontmatter {
  const lines = text.split('\n');
  if (lines[0]?.trim() !== '---') {
    return { hasBlock: false, block: null, fields: {}, error: null };
  }
  let close = -1;
  for (let i = 1; i < lines.length; i += 1) {
    if (lines[i].trim() === '---') {
      close = i;
      break;
    }
  }
  if (close < 0) return { hasBlock: true, block: null, fields: {}, error: 'unclosed' };

  const fields: Record<string, FrontmatterValue> = {};
  let listKey: string | null = null;
  for (const line of lines.slice(1, close)) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith('#')) continue;
    const item = /^-\s+(.*)$/.exec(trimmed);
    if (item && listKey) {
      const current = fields[listKey];
      if (Array.isArray(current)) current.push(unquote(item[1] ?? ''));
      continue;
    }
    const colon = line.indexOf(':');
    if (colon < 0) continue;
    const key = line.slice(0, colon).trim();
    if (!key) continue;
    const raw = line.slice(colon + 1).trim();
    if (!raw) {
      fields[key] = [];
      listKey = key;
      continue;
    }
    listKey = null;
    if (raw.startsWith('[')) {
      fields[key] = splitInlineList(raw);
    } else {
      fields[key] = unquote(raw);
    }
  }
  return { hasBlock: true, block: lines.slice(1, close).join('\n'), fields, error: null };
}

function asList(fields: Record<string, FrontmatterValue>, key: string): string[] {
  const value = fields[key];
  if (Array.isArray(value)) return value.filter(Boolean);
  if (typeof value === 'string' && value) return [value];
  return [];
}

/**
 * The editor's hints, from the note's own text.
 *
 * All of these are warnings, not gates: the server owns the real validation,
 * and an entity note written before `symbols` was required should still open
 * and save. The UI labels them as checks rather than errors.
 */
export function frontmatterIssues(text: string): FrontmatterIssue[] {
  const parsed = parseFrontmatter(text);
  const issues: FrontmatterIssue[] = [];
  if (!parsed.hasBlock) {
    issues.push({ code: 'missing', field: 'frontmatter' });
    return issues;
  }
  if (parsed.error === 'unclosed' || parsed.block === null) {
    issues.push({ code: 'unclosed', field: 'frontmatter' });
    return issues;
  }

  const type = typeof parsed.fields.type === 'string' ? parsed.fields.type.toLowerCase() : '';
  if (!type) {
    issues.push({ code: 'typeMissing', field: 'type' });
  } else if (!KNOWN_TYPES.has(type)) {
    issues.push({ code: 'typeUnknown', field: 'type', value: type });
  }

  for (const key of ['symbols', 'sectors', 'tags'] as const) {
    const value = parsed.fields[key];
    if (value !== undefined && !Array.isArray(value)) {
      issues.push({ code: 'listExpected', field: key });
    }
  }

  if (type === 'entity' && asList(parsed.fields, 'symbols').length === 0) {
    issues.push({ code: 'entityMissingSymbols', field: 'symbols' });
  }
  if (type === 'sector' && asList(parsed.fields, 'sectors').length === 0) {
    issues.push({ code: 'sectorMissingSectors', field: 'sectors' });
  }

  const confidence = parsed.fields.confidence;
  if (typeof confidence === 'string' && confidence && !['high', 'medium', 'low'].includes(confidence)) {
    issues.push({ code: 'badConfidence', field: 'confidence', value: confidence });
  }
  for (const field of ['created', 'updated'] as const) {
    const value = parsed.fields[field];
    if (typeof value === 'string' && value && !DATE.test(value)) {
      issues.push({ code: 'badDate', field, value });
    }
  }

  return issues;
}
