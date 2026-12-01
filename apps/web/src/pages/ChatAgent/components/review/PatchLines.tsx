import React from 'react';
import { cn } from '@/lib/utils';
import { parsePatch } from './diff';

/** A plain unified diff, used where there is no review to anchor comments to. */
export function PatchLines({ patch }: { patch: string }): React.ReactElement {
  return (
    <div className="font-mono text-xs leading-5">
      {parsePatch(patch).map((line, index) => {
        if (line.kind === 'hunk') {
          return <div key={index} className="bg-blue-500/10 px-3 py-1 text-blue-400">{line.text}</div>;
        }
        return (
          <div
            key={index}
            className={cn(
              'flex min-w-max items-start gap-2 px-2',
              line.kind === 'add' && 'bg-green-500/10',
              line.kind === 'del' && 'bg-red-500/10',
            )}
          >
            <span className="w-10 shrink-0 text-right text-[10px]" style={{ color: 'var(--color-text-tertiary)' }}>{line.oldNo ?? ''}</span>
            <span className="w-10 shrink-0 text-right text-[10px]" style={{ color: 'var(--color-text-tertiary)' }}>{line.newNo ?? ''}</span>
            <span className="w-4 shrink-0 text-center">{line.kind === 'add' ? '+' : line.kind === 'del' ? '-' : ' '}</span>
            <span className="whitespace-pre">{line.text}</span>
          </div>
        );
      })}
    </div>
  );
}
