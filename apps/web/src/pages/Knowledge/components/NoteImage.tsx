/**
 * An attachment inside the vault (`![[assets/chart.png]]`, or an ordinary
 * `![](assets/chart.png)`).
 *
 * The bytes come from the authed workspace download route, so the image cannot
 * be an `<img src>`: an image element sends no Bearer token, and the address
 * would have to be assembled here. It is fetched as a blob and drawn from an
 * object URL, the same path the chat's own images take.
 *
 * Decoded blobs are cached for the session (a note redrawn on every keystroke of
 * the search box would otherwise refetch every picture), and the cache is
 * dropped at sign-out with everything else that holds the account's files.
 */
import { useEffect, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { authSessionCheck, registerAuthReset } from '@/lib/authResets';
import { useHomeWorkspaceId } from '@/hooks/useHomeWorkspace';
import { downloadVaultFile } from '../utils/api';
import { attachmentCacheKey, resolveAttachmentCandidates } from '../utils/vaultTree';

/** `{workspace id}:{vault path}` → object URL. */
const blobCache = new Map<string, string>();
registerAuthReset(() => {
  blobCache.forEach((url) => URL.revokeObjectURL(url));
  blobCache.clear();
});

type LoadState = 'loading' | 'loaded' | 'error';

export default function NoteImage({
  src,
  alt,
  notePath,
}: {
  /** The attachment as the note spells it, relative to the vault. */
  src: string;
  alt?: string;
  /** The note the image is drawn in — a bare name resolves against its folder. */
  notePath: string;
}) {
  const { t } = useTranslation();
  const workspaceId = useHomeWorkspaceId();
  const candidates = resolveAttachmentCandidates(notePath, src);
  // The key is the whole resolution request, not its first candidate: two
  // spellings can start at the same path while only one may fall back to root.
  const key = attachmentCacheKey(workspaceId, candidates);
  const [state, setState] = useState<LoadState>(() =>
    key && blobCache.has(key) ? 'loaded' : 'loading',
  );
  const [url, setUrl] = useState<string | null>(() => (key ? blobCache.get(key) ?? null : null));

  useEffect(() => {
    if (!workspaceId) return;
    const cached = blobCache.get(key);
    if (cached) {
      setUrl(cached);
      setState('loaded');
      return;
    }
    let cancelled = false;
    const current = authSessionCheck();
    setState('loading');
    // Read the candidates again here rather than closing over the render's
    // array: a fresh array every render would restart the fetch on any parent
    // re-render.
    const readings = resolveAttachmentCandidates(notePath, src);

    // Nearest first: the note's own folder, then the vault root.
    void (async () => {
      for (const candidate of readings) {
        try {
          const fetched = await downloadVaultFile(workspaceId, candidate);
          if (cancelled || !current()) {
            URL.revokeObjectURL(fetched);
            return;
          }
          blobCache.set(key, fetched);
          setUrl(fetched);
          setState('loaded');
          return;
        } catch {
          // Try the next reading; the last failure is the one that shows.
        }
      }
      if (!cancelled) setState('error');
    })();

    return () => {
      cancelled = true;
    };
  }, [key, workspaceId, notePath, src]);

  if (state === 'error' || !workspaceId) {
    return (
      <span className="knowledge-image-missing" role="note">
        {t('knowledge.note.imageMissing', { name: alt || src.split('/').pop() })}
      </span>
    );
  }

  if (state === 'loading' || !url) {
    return <span className="knowledge-image-loading" aria-hidden="true" />;
  }

  return (
    <img
      className="knowledge-image"
      src={url}
      alt={alt ?? ''}
      loading="lazy"
      onError={() => {
        // Out of the cache too, or a repaired file keeps showing the broken bytes.
        if (blobCache.get(key) === url) {
          blobCache.delete(key);
          URL.revokeObjectURL(url);
        }
        setState('error');
      }}
    />
  );
}
