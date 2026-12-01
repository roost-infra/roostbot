export type DiffLine = {
  kind: 'ctx' | 'add' | 'del' | 'hunk';
  oldNo?: number;
  newNo?: number;
  text: string;
};

/** Split a unified patch into lines carrying old/new numbers for anchoring. */
export function parsePatch(patch: string): DiffLine[] {
  const out: DiffLine[] = [];
  let oldNo = 0;
  let newNo = 0;
  for (const raw of patch.split('\n')) {
    if (raw.startsWith('@@')) {
      const match = /^@@ -(\d+)(?:,\d+)? \+(\d+)(?:,\d+)? @@/.exec(raw);
      if (match) {
        oldNo = Number(match[1]);
        newNo = Number(match[2]);
      }
      out.push({ kind: 'hunk', text: raw });
    } else if (raw.startsWith('+') && !raw.startsWith('+++')) {
      out.push({ kind: 'add', newNo, text: raw.slice(1) });
      newNo += 1;
    } else if (raw.startsWith('-') && !raw.startsWith('---')) {
      out.push({ kind: 'del', oldNo, text: raw.slice(1) });
      oldNo += 1;
    } else if (raw.startsWith(' ')) {
      out.push({ kind: 'ctx', oldNo, newNo, text: raw.slice(1) });
      oldNo += 1;
      newNo += 1;
    } else if (raw && !raw.startsWith('\\')) {
      out.push({ kind: 'ctx', text: raw });
    }
  }
  return out;
}
