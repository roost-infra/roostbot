import { useNavigate } from 'react-router';
import { useTranslation } from 'react-i18next';
import { Button } from '@/components/ui/button';

export interface RouteNotFoundProps {
  /** Catalog key for the sentence under the title. Defaults to the generic
   *  "this link is out of date" copy. */
  descriptionKey?: string;
  /** Present when the failure was momentary and the check can be asked again;
   *  a 404 has nothing to retry. */
  onRetry?: () => void;
  retrying?: boolean;
  testId?: string;
}

/**
 * The chat section's "this link names nothing" page: a conversation that no
 * longer exists, or a link whose id is neither a workspace nor a thread.
 *
 * It renders inside the app shell (the sidebar stays, so the way out is one
 * click away) and never rewrites the URL. A dead link is still the history
 * entry the user arrived through; replacing it would swallow that entry and
 * take Back with it, which is the bug this page exists to stop papering over
 * with a silent redirect to the gallery.
 */
export default function RouteNotFound({
  descriptionKey,
  onRetry,
  retrying = false,
  testId = 'route-not-found',
}: RouteNotFoundProps) {
  const { t } = useTranslation();
  const navigate = useNavigate();

  return (
    <div
      className="h-full flex flex-col"
      data-testid={testId}
      style={{ backgroundColor: 'var(--color-bg-page)' }}
    >
      <div className="chrome-drag-strip" aria-hidden="true" />
      <div className="flex-1 min-h-0 flex items-center justify-center px-6">
        <div className="flex flex-col items-center gap-3 max-w-md text-center">
          <svg
            width="44"
            height="44"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            strokeWidth="1.5"
            strokeLinecap="round"
            strokeLinejoin="round"
            aria-hidden="true"
            style={{ color: 'var(--color-text-tertiary)', opacity: 0.6 }}
          >
            <path d="M9.88 9.88a3 3 0 1 0 4.24 4.24" />
            <path d="M10.73 5.08A10.43 10.43 0 0 1 12 5c7 0 10 7 10 7a13.16 13.16 0 0 1-1.67 2.68" />
            <path d="M6.61 6.61A13.53 13.53 0 0 0 2 12s3 7 10 7a9.74 9.74 0 0 0 5.39-1.61" />
            <line x1="2" y1="2" x2="22" y2="22" />
          </svg>
          <h1
            className="text-base font-medium"
            style={{ color: 'var(--color-text-primary)' }}
          >
            {t('chat.routeMissing.title')}
          </h1>
          <p className="text-sm" style={{ color: 'var(--color-text-secondary)' }}>
            {t(descriptionKey ?? 'chat.routeMissing.description')}
          </p>
          <div className="flex flex-wrap items-center justify-center gap-2 mt-2">
            <Button onClick={() => navigate('/chat')}>
              {t('chat.routeMissing.backToWorkspaces')}
            </Button>
            <Button variant="outline" onClick={() => navigate('/dashboard')}>
              {t('chat.routeMissing.goHome')}
            </Button>
            {onRetry ? (
              <Button variant="ghost" onClick={onRetry} disabled={retrying}>
                {t('common.retry')}
              </Button>
            ) : null}
          </div>
        </div>
      </div>
    </div>
  );
}
