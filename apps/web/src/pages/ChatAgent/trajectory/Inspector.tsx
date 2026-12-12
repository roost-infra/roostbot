import type { ReactElement } from 'react';
import { useTranslation } from 'react-i18next';
import { formatTimestamp } from '@/lib/format';
import { useLocale } from '@/hooks/useLocale';
import { formatDurationMs } from './overview';
import type { TrajectoryRecord, TrajectoryTurn } from './project';
import { kindLabel, statusLabel } from './labels';

/** The selected record: its own text, and only the clocks and counts that were stored. */
export function Inspector({
  record,
  turn,
}: {
  record: TrajectoryRecord | null;
  turn: TrajectoryTurn | null;
}): ReactElement {
  const { t } = useTranslation();
  const locale = useLocale();
  return (
    <aside
      aria-label={t('chat.trajectory.inspector.title')}
      className="flex min-h-0 flex-col overflow-auto border-[var(--color-border-muted)] bg-[var(--color-bg-page)] max-lg:max-h-[42%] max-lg:border-t lg:w-80 lg:shrink-0 lg:border-l"
    >
      {!record ? (
        <p className="px-4 py-6 text-[13px]" style={{ color: 'var(--color-text-tertiary)' }}>
          {t('chat.trajectory.inspector.empty')}
        </p>
      ) : (
        <div className="flex flex-col gap-4 px-4 py-3 text-[13px] leading-5">
          <header className="flex items-baseline justify-between gap-3">
            <h2 className="truncate font-medium" style={{ color: 'var(--color-text-primary)' }}>
              {record.kind === 'tool' || record.kind === 'command' ? record.title : kindLabel(t, record.kind)}
            </h2>
            <span style={{ color: 'var(--color-text-tertiary)' }}>{statusLabel(t, record.status, record.inProgress)}</span>
          </header>
          <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1">
            <Field label={t('chat.trajectory.inspector.start')} value={clock(record.startedAtMs, locale, t('chat.trajectory.inspector.notRecorded'))} />
            <Field label={t('chat.trajectory.inspector.end')} value={clock(record.endedAtMs, locale, t('chat.trajectory.inspector.notRecorded'))} />
            <Field label={t('chat.trajectory.inspector.duration')} value={record.durationMs !== undefined ? formatDurationMs(record.durationMs) : t('chat.trajectory.inspector.notRecorded')} />
            {record.imageCount !== undefined && (
              <Field label={t('chat.trajectory.inspector.images')} value={String(record.imageCount)} />
            )}
          </dl>
          <UsageBlock
            title={t('chat.trajectory.inspector.turnUsage')}
            input={turn?.usage?.inputTokens}
            output={turn?.usage?.outputTokens}
            cacheRead={turn?.usage?.cacheReadTokens}
            cacheWrite={turn?.usage?.cacheWriteTokens}
            modelMs={turn?.usage?.modelMs}
            blank={t('chat.trajectory.inspector.notRecorded')}
          />
          {record.usage && (
            <UsageBlock
              title={t('chat.trajectory.inspector.subagentUsage')}
              input={record.usage.inputTokens}
              output={record.usage.outputTokens}
              blank={t('chat.trajectory.inspector.notRecorded')}
            />
          )}
          <Body label={t('chat.trajectory.inspector.input')} text={record.input} blank={t('chat.trajectory.inspector.notRecorded')} />
          <Body label={t('chat.trajectory.inspector.output')} text={record.output} blank={t('chat.trajectory.inspector.notRecorded')} />
        </div>
      )}
    </aside>
  );
}

function Field({ label, value }: { label: string; value: string }): ReactElement {
  return (
    <>
      <dt style={{ color: 'var(--color-text-tertiary)' }}>{label}</dt>
      <dd className="truncate" style={{ color: 'var(--color-text-primary)' }}>{value}</dd>
    </>
  );
}

function Body({ label, text, blank }: { label: string; text: string | undefined; blank: string }): ReactElement {
  return (
    <section>
      <h3 className="mb-1" style={{ color: 'var(--color-text-tertiary)' }}>{label}</h3>
      <pre
        className="max-h-48 overflow-auto whitespace-pre-wrap break-words font-[inherit]"
        style={{ color: text ? 'var(--color-text-primary)' : 'var(--color-text-tertiary)' }}
      >
        {text ? text : blank}
      </pre>
    </section>
  );
}

function UsageBlock({
  title,
  input,
  output,
  cacheRead,
  cacheWrite,
  modelMs,
  blank,
}: {
  title: string;
  input: number | undefined;
  output: number | undefined;
  cacheRead?: number;
  cacheWrite?: number;
  modelMs?: number;
  blank: string;
}): ReactElement {
  const { t } = useTranslation();
  const recorded = input !== undefined || output !== undefined;
  return (
    <section>
      <h3 className="mb-1" style={{ color: 'var(--color-text-tertiary)' }}>{title}</h3>
      {!recorded ? (
        <p style={{ color: 'var(--color-text-tertiary)' }}>{blank}</p>
      ) : (
        <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1">
          <Field label={t('chat.trajectory.inspector.inputTokens')} value={String(input ?? 0)} />
          <Field label={t('chat.trajectory.inspector.outputTokens')} value={String(output ?? 0)} />
          {cacheRead !== undefined && <Field label={t('chat.trajectory.inspector.cacheRead')} value={String(cacheRead)} />}
          {cacheWrite !== undefined && <Field label={t('chat.trajectory.inspector.cacheWrite')} value={String(cacheWrite)} />}
          <Field
            label={t('chat.trajectory.inspector.modelTime')}
            value={modelMs !== undefined ? formatDurationMs(modelMs) : blank}
          />
        </dl>
      )}
    </section>
  );
}

function clock(ms: number | undefined, locale: string, blank: string): string {
  if (ms === undefined) return blank;
  return formatTimestamp(new Date(ms).toISOString(), locale);
}
