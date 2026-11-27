/**
 * A surface whose upstream capability is switched off.
 *
 * The rule these surfaces follow: a capability that is not configured is
 * *hidden*, not attempted. A widget whose data endpoint would answer 503 says
 * so here instead of drawing an empty chart or an error it cannot explain.
 */
import { PowerOff } from 'lucide-react';
import { useTranslation } from 'react-i18next';
import { cn } from '@/lib/utils';

export function FeatureOff({
  /** Surface-specific sentence; the shared description is the default. */
  hint,
  className,
}: {
  hint?: string;
  className?: string;
}) {
  const { t } = useTranslation();
  return (
    <div
      data-testid="feature-off"
      data-feature-off=""
      className={cn('flex h-full w-full flex-col items-center justify-center gap-1.5 p-4 text-center', className)}
      style={{ color: 'var(--color-text-tertiary)' }}
    >
      <PowerOff aria-hidden className="h-5 w-5" style={{ color: 'var(--color-icon-muted)' }} />
      <p className="text-xs font-medium" style={{ color: 'var(--color-text-secondary)' }}>
        {t('common.featureOff.title')}
      </p>
      <p className="max-w-64 text-[0.6875rem] leading-snug">
        {hint ?? t('common.featureOff.description')}
      </p>
    </div>
  );
}
