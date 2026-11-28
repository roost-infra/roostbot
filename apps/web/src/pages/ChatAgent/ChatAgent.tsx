import React, { Suspense, useCallback, useMemo, useState, useEffect, useRef } from 'react';
import { useParams, useNavigate, useLocation } from 'react-router';
import { useTranslation } from 'react-i18next';
import { SwapCell } from '@/components/ui/crossfade';
import { Loader } from '@/components/ui/loader';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useIsMobile } from '@/hooks/useIsMobile';
import { useWorkspace } from '@/hooks/useWorkspace';
import { apiErrorStatus } from '@/api/errors';
import { queryKeys } from '../../lib/queryKeys';
import { threadDetailQuery } from './utils/threadQueries';
import { threadGalleryQuery } from './utils/threadGalleryQuery';
import { threadAliasOutcome, threadAliasTarget, type ThreadAliasOutcome } from './utils/threadAlias';
import { getChatSession } from './hooks/utils/chatSessionRestore';
import { useChatViewCache } from './hooks/useChatViewCache';
import { useDeletedThreads } from '@/lib/deletedThreads';
import { useActiveThreadPublisher } from '@/lib/threadLifecycle/useActiveThreadPublisher';
import { useWarmWorkspaceSandbox } from './hooks/useWarmWorkspaceSandbox';
import { useComputerStatusFanout } from './hooks/useComputers';
import { warmWorkspace } from './utils/warmWorkspace';
import { isValidUuid } from './utils/uuid';
import { threadRouteFailure } from './utils/threadRouteGuard';
import ChatView from './components/ChatView';
import ComputersDialogHost from './components/ComputersDialogHost';
import RouteNotFound from './components/RouteNotFound';
import { closeComputerSpec, closeComputersPanel } from './hooks/computerPanelStore';
import './ChatAgent.css';

const WorkspaceGallery = React.lazy(() => import('./components/WorkspaceGallery'));
const ThreadGallery = React.lazy(() => import('./components/ThreadGallery'));

// Cache key format used by useChatViewCache — `${workspaceId}-${threadId}`.
// Only needed by cache.updateKey() calls; the resolvingRef below is keyed by
// workspaceId alone (one __default__→real resolution per workspace at a time).
const resolvingKey = (wsId: string, tid: string) => `${wsId}-${tid}`;

/** The alias probe's query key while no alias is on screen. The query is
 *  disabled there, so this id is never fetched; it only keeps the hook call
 *  unconditional. */
const NO_ALIAS_PROBE = '__no_workspace_alias__';

/** One `/chat/:workspaceId` alias and what was made of it. `corrected` records
 *  that the URL was already fixed, so returning to it (Back) replaces the entry
 *  instead of pushing the user forward again. */
interface AliasRepair {
  outcome: ThreadAliasOutcome;
  corrected: boolean;
}

interface LocationState {
  workspaceId?: string;
  workspaceName?: string;
  workspaceStatus?: string | null;
  initialMessage?: string;
  fromThreadId?: string;
  fromWorkspaceId?: string;
  [key: string]: unknown;
}

interface ThreadErrorResponse {
  response?: { status?: number };
}

/**
 * ChatAgent Component
 *
 * Main component for the chat module that handles routing:
 * - /chat -> Shows workspace gallery
 * - /chat/:workspaceId -> Shows thread gallery for specific workspace
 * - /chat/t/:threadId -> Shows chat interface for specific thread
 *
 * Uses React Router to determine which view to display.
 */
function ChatAgent(): React.ReactElement | null {
  const { workspaceId: rawUrlWorkspaceId, threadId, taskId } = useParams<{ workspaceId?: string; threadId?: string; taskId?: string }>();
  const navigate = useNavigate();
  const location = useLocation();
  const { t } = useTranslation();
  const isMobile = useIsMobile();
  const state = location.state as LocationState | null;

  // Malformed workspace ids from the URL or navigation state are treated as
  // absent so they never reach workspace routes or API calls.
  const urlWorkspaceId = isValidUuid(rawUrlWorkspaceId) ? rawUrlWorkspaceId : undefined;
  const stateWorkspaceId = state?.workspaceId && isValidUuid(state.workspaceId) ? state.workspaceId : null;

  // The route-level threadId is what the user is actually looking at — publish
  // it so a run finishing on the visible thread never gets an unseen dot, and
  // opening a finished thread stamps the durable seen cursor.
  useActiveThreadPublisher(threadId);

  // The Computers dialogs mount with this page, so leaving the section (a
  // back gesture skips their close) must close them too; left open, they
  // would come back on the next visit and hold the stale-build reload.
  useEffect(() => () => {
    closeComputersPanel();
    closeComputerSpec();
  }, []);

  // Session restore: when landing at /chat (gallery) with a saved session,
  // navigate to the deep route. This creates the natural history stack:
  // [previous page] → /chat → /chat/:workspaceId or /chat/t/:threadId
  // so Safari's back gesture goes to WorkspaceGallery, not the previous page.
  // Read session synchronously (before WorkspaceGallery mounts and clears it).
  const pendingSessionRef = useRef<ReturnType<typeof getChatSession>>(undefined as any);
  if (pendingSessionRef.current === undefined) {
    pendingSessionRef.current = (!urlWorkspaceId && !threadId) ? getChatSession() : null;
  }
  useEffect(() => {
    const session = pendingSessionRef.current;
    pendingSessionRef.current = null;
    if (!session) return;
    if (session.threadId && isValidUuid(session.threadId)) {
      navigate(`/chat/t/${session.threadId}`, {
        state: { workspaceId: isValidUuid(session.workspaceId) ? session.workspaceId : null },
      });
    } else if (isValidUuid(session.workspaceId)) {
      navigate(`/chat/${session.workspaceId}`);
    }
  }, []); // eslint-disable-line react-hooks/exhaustive-deps

  // The workspace last in view, which a new thread (`__default__`) opens in
  // when the navigation names none.
  const [resolvedWorkspaceId, setResolvedWorkspaceId] = useState<string | null>(
    urlWorkspaceId || stateWorkspaceId || null
  );
  const needsThreadLookup = !!threadId && threadId !== '__default__' && !urlWorkspaceId && !stateWorkspaceId;

  const threadLookup = useQuery({
    ...threadDetailQuery(threadId!),
    enabled: needsThreadLookup,
  });
  const resolvedThread = threadLookup.data;
  const threadError = threadLookup.error;

  const accessDenied = (threadError as ThreadErrorResponse | null)?.response?.status === 403;

  // A dead thread link keeps its URL: the missing-state page explains it, and
  // Back still reaches the page the user came from. Only the state is derived
  // here; the redirect-to-gallery effect this replaced is gone (it swallowed
  // the history entry).
  const threadFailure = threadRouteFailure(needsThreadLookup, threadError, accessDenied, !!resolvedThread);
  const threadPending = needsThreadLookup && !resolvedThread && !threadError;

  // ---- `/chat/:workspaceId` alias repair ---------------------------------
  //
  // Old and hand-written thread links put the thread id in the workspace slot.
  // The workspace detail query is what decides a link is stale — not the thread
  // query, which this route never runs. Once it 404s, ask the threads API
  // whether the id names a thread: 200 corrects the URL to /chat/t/{id} (with
  // the workspace in navigation state, so the thread page need not look it up
  // again); 404 renders the missing-state page instead of silently replacing
  // the entry with the gallery.
  const [aliasRepairs, setAliasRepairs] = useState<Record<string, AliasRepair>>({});
  const settledAlias = urlWorkspaceId ? aliasRepairs[urlWorkspaceId] : undefined;
  // Once an id has an answer, the workspace query has nothing left to say.
  // Disabling it is what keeps returning to the alias (Back) from asking
  // `/workspaces/{thread}` a second time.
  const { error: workspaceError } = useWorkspace(settledAlias ? null : urlWorkspaceId);
  const workspaceMissing = !!urlWorkspaceId && (!!settledAlias || apiErrorStatus(workspaceError) === 404);

  const aliasProbeId = workspaceMissing ? urlWorkspaceId! : null;
  const aliasRepair = aliasProbeId ? aliasRepairs[aliasProbeId] : undefined;
  const aliasProbe = useQuery({
    ...threadDetailQuery(aliasProbeId ?? NO_ALIAS_PROBE),
    // Once an id has an answer it is never probed again: the map is the memory
    // that keeps a 404 (or a corrected URL) from re-triggering on every render.
    enabled: !!aliasProbeId && !aliasRepair,
  });
  const probeOutcome = useMemo(
    () => (aliasProbeId ? aliasRepair?.outcome ?? threadAliasOutcome(aliasProbe.data, aliasProbe.error) : null),
    [aliasProbeId, aliasRepair, aliasProbe.data, aliasProbe.error],
  );

  // A URL this tab opened on has no in-app page behind it, so its correction
  // replaces the entry: Back then reaches the referrer instead of reloading the
  // alias and correcting it again forever. A link followed inside the app is
  // pushed, so Back returns to the page it was followed from.
  const aliasIsDocumentEntry = location.key === 'default';

  useEffect(() => {
    if (!aliasProbeId || !probeOutcome) return;
    const target = threadAliasTarget(probeOutcome);
    if (!target) {
      // 'missing' is final; 'unavailable' stays out of the map so its retry
      // can ask the API again.
      if (probeOutcome.kind !== 'missing') return;
      setAliasRepairs(prev =>
        prev[aliasProbeId] ? prev : { ...prev, [aliasProbeId]: { outcome: probeOutcome, corrected: false } },
      );
      return;
    }
    const alreadyCorrected = aliasRepair?.corrected ?? false;
    if (!aliasRepair) {
      setAliasRepairs(prev =>
        prev[aliasProbeId] ? prev : { ...prev, [aliasProbeId]: { outcome: probeOutcome, corrected: true } },
      );
    }
    navigate(target.pathname, {
      state: target.state,
      replace: alreadyCorrected || aliasIsDocumentEntry,
    });
  }, [aliasProbeId, probeOutcome, aliasRepair, aliasIsDocumentEntry, navigate]);

  // __default__ with lost state — redirect. The query goes along: a brokerage
  // connect started on this page comes back to it by a full load, which loses
  // the state, and its callback params are what the onboarding sheet reads.
  useEffect(() => {
    if (threadId === '__default__' && !resolvedWorkspaceId) {
      navigate({ pathname: '/chat', search: location.search }, { replace: true });
    }
  }, [threadId, resolvedWorkspaceId, navigate, location.search]);

  // LRU cache for ChatView instances — keeps up to 5 alive simultaneously
  const cache = useChatViewCache();

  // A thread deleted in this tab: its cached view goes once it is off screen,
  // and arriving at its route (Back to an entry that still names it) leaves
  // for its workspace instead of making a view. Only on arrival: the sidebar
  // moves off a thread it deletes on its own, to the next one.
  const deletedThreads = useDeletedThreads();
  const threadDeleted = !!threadId && deletedThreads.has(threadId);
  useEffect(() => {
    cache.evict(deletedThreads, threadId);
  }, [deletedThreads, threadId]); // eslint-disable-line react-hooks/exhaustive-deps

  // A thread belongs to one workspace, so the workspace in view before it is
  // no stand-in when the navigation names none (back/forward to an entry
  // without state, a link from outside the chat): a view made under it was a
  // second view of the thread, which loaded it again and stayed cached. Its
  // own comes from the navigation, a cached view of it, or the lookup, and
  // until one of them has it no view is made.
  const incomingWsId = urlWorkspaceId || stateWorkspaceId || null;
  const lookedUpWsId = (resolvedThread as Record<string, unknown> | undefined)?.workspace_id as string | undefined;
  const workspaceId = threadId && threadId !== '__default__'
    ? incomingWsId || cache.entries.find(e => e.threadId === threadId)?.workspaceId || lookedUpWsId || null
    : incomingWsId || resolvedWorkspaceId;

  // Use synchronous update to avoid stale workspace on first render after navigation
  if (workspaceId && workspaceId !== resolvedWorkspaceId) {
    setResolvedWorkspaceId(workspaceId);
  }
  // The workspace on screen: a thread's, or the one whose threads are listed.
  // The gallery of every workspace shows none, whatever was resolved last.
  const shownWorkspaceId = (threadId || urlWorkspaceId) ? workspaceId : null;

  const queryClient = useQueryClient();

  // Proactively warm the sandbox the moment a user enters a workspace.
  // Covers direct URL nav, refresh, and back-button — the gallery-click
  // path also calls warmWorkspace via handleWorkspaceSelect; both share
  // the same in-flight dedupe Map.
  const warmingState = useWarmWorkspaceSandbox(workspaceId);

  // One watch for every machine in flight, mounted above all three surfaces
  // that can start or stop one (the gallery, the thread gallery's panel, the
  // file panel's). Each of them arms it the same way, by writing the action's
  // own status into the cache, so the watch cannot live on one of them.
  useComputerStatusFanout();

  // Track in-progress __default__ → real threadId resolutions. Keyed by workspaceId:
  // at most one such resolution can be in flight per workspace (a fresh __default__
  // can't be created while the previous one is still bridging, because the source-side
  // check below blocks it). Bridges the gap between async cache.updateKey() and
  // immediate navigate().
  const resolvingRef = useRef(new Map<string, { oldThreadId: string; newThreadId: string }>());

  // Ensure cache entry exists before first paint so chatViews is never empty
  // when threadId is set (same setState-during-render pattern as setResolvedWorkspaceId above).
  if (threadId && workspaceId && !threadDeleted && !cache.entries.some(e => e.workspaceId === workspaceId && e.threadId === threadId)) {
    // Don't create a duplicate entry if a resolution touches this threadId — either as
    // the target (URL is ahead, cache hasn't renamed yet) or as the source (cache is
    // ahead, URL still points at the old __default__). Without this check, the
    // intermediate render between cache.updateKey committing and navigate() landing
    // spawns a duplicate __default__ entry, which mounts a fresh ChatView and kicks
    // off a new backend thread — the root of the __default__ ↔ new-GUID flicker.
    const pending = resolvingRef.current.get(workspaceId);
    const isBridging = !!pending && (pending.oldThreadId === threadId || pending.newThreadId === threadId);
    if (!isBridging) {
      const cached = queryClient.getQueryData(queryKeys.workspaces.detail(workspaceId)) as Record<string, unknown> | undefined;
      const wsName = (cached?.name as string) || state?.workspaceName || '';
      cache.touch({ workspaceId, threadId, workspaceName: wsName, initialTaskId: taskId });
    }
  }

  // Promote to MRU and update metadata (workspace name, taskId) on subsequent renders.
  // Only the target-side check is needed here: this effect is dep-gated on [threadId,
  // workspaceId], so it re-fires exactly once after navigate() lands on the new threadId.
  // Before that fire, the set-during-render block above already handles the bridge window.
  useEffect(() => {
    if (!threadId || !workspaceId) return;
    if (threadDeleted) {
      navigate(`/chat/${workspaceId}`, { replace: true });
      return;
    }
    const pending = resolvingRef.current.get(workspaceId);
    if (pending && pending.newThreadId === threadId) return;
    const cached = queryClient.getQueryData(queryKeys.workspaces.detail(workspaceId)) as Record<string, unknown> | undefined;
    const wsName = (cached?.name as string) || state?.workspaceName || '';
    cache.touch({ workspaceId, threadId, workspaceName: wsName, initialTaskId: taskId });
  }, [threadId, workspaceId]); // eslint-disable-line react-hooks/exhaustive-deps

  // Clean resolvingRef once updateKey's setEntries commits. Two triggers:
  //   (1) target is present → rename succeeded, bridge window closed
  //   (2) source is absent → entry was either renamed away OR LRU-evicted; either
  //       way the ref is orphaned and must not leak (a stale ref would suppress a
  //       future touch for the same threadId and blank out the view).
  useEffect(() => {
    if (resolvingRef.current.size === 0) return;
    const resolved: string[] = [];
    for (const [wsId, { oldThreadId, newThreadId }] of resolvingRef.current) {
      const targetExists = cache.entries.some(e => e.workspaceId === wsId && e.threadId === newThreadId);
      const sourceExists = cache.entries.some(e => e.workspaceId === wsId && e.threadId === oldThreadId);
      if (targetExists || !sourceExists) {
        resolved.push(wsId);
      }
    }
    for (const key of resolved) {
      resolvingRef.current.delete(key);
    }
  }, [cache.entries]);

  /**
   * Handles workspace selection from gallery
   * Passes workspace name via route state to avoid refetching all workspaces
   */
  const handleWorkspaceSelect = useCallback((selectedWorkspaceId: string, workspaceName?: string, workspaceStatus?: string) => {
    if (!isValidUuid(selectedWorkspaceId)) return;
    if (workspaceStatus === 'stopped') {
      void warmWorkspace(selectedWorkspaceId, queryClient);
    }
    navigate(`/chat/${selectedWorkspaceId}`, {
      state: {
        workspaceName: workspaceName || 'Workspace',
        workspaceStatus: workspaceStatus || null,
      },
    });
  }, [navigate, queryClient]);

  const handleBackToWorkspaceGallery = useCallback(() => {
    navigate('/chat');
  }, [navigate]);

  const handleBackToThreadGallery = useCallback(() => {
    if (workspaceId) {
      // Preserve workspace name and status when navigating back from chat
      const cached = queryClient.getQueryData(queryKeys.workspaces.detail(workspaceId)) as Record<string, unknown> | undefined;
      navigate(`/chat/${workspaceId}`, {
        state: {
          workspaceName: cached?.name || state?.workspaceName,
          workspaceStatus: state?.workspaceStatus || null,
        },
      });
    } else {
      navigate('/chat');
    }
  }, [navigate, workspaceId, state, queryClient]);

  const handleThreadSelect = useCallback((selectedWorkspaceId: string, selectedThreadId: string) => {
    navigate(`/chat/t/${selectedThreadId}`, {
      state: {
        workspaceId: selectedWorkspaceId,
        workspaceStatus: state?.workspaceStatus || null,
      },
    });
  }, [navigate, state]);

  /**
   * Prefetch thread data on workspace card hover. Must go through the SAME
   * infinite query the gallery mounts — a finite payload on that key reads
   * back as `data.pages === undefined` and ghosts the whole list.
   */
  const prefetchThreads = useCallback((wsId: string) => {
    queryClient.prefetchInfiniteQuery(threadGalleryQuery(wsId, false));
  }, [queryClient]);

  // Determine view key for AnimatePresence transitions (gallery views only)
  const viewKey = urlWorkspaceId
    ? `threads-${urlWorkspaceId}`
    : 'gallery';

  // Gallery content (workspace gallery or thread gallery)
  let galleryContent: React.ReactNode = null;
  if (!threadId) {
    if (urlWorkspaceId) {
      if (workspaceMissing) {
        // The workspace lookup answered 404. Until the thread probe answers, a
        // loader holds the pane (no white frame); after it, either the
        // correction is already on its way or the link names nothing.
        const checkingLink = !probeOutcome || probeOutcome.kind === 'thread';
        galleryContent = checkingLink ? (
          <div
            className="h-full flex items-center justify-center gap-2"
            style={{ color: 'var(--color-text-tertiary)' }}
          >
            <Loader size={14} label={t('chat.routeMissing.checking')} />
            <span className="text-sm">{t('chat.routeMissing.checking')}</span>
          </div>
        ) : (
          <RouteNotFound
            descriptionKey={
              probeOutcome.kind === 'unavailable' ? 'chat.routeMissing.unavailable' : undefined
            }
            onRetry={
              probeOutcome.kind === 'unavailable' ? () => { void aliasProbe.refetch(); } : undefined
            }
            retrying={aliasProbe.isFetching}
          />
        );
      } else {
        galleryContent = (
          <Suspense fallback={null}>
            <ThreadGallery
              workspaceId={urlWorkspaceId}
              onBack={handleBackToWorkspaceGallery}
              onThreadSelect={handleThreadSelect}
            />
          </Suspense>
        );
      }
    } else {
      galleryContent = (
        <Suspense fallback={<div style={{ height: '100%', background: 'var(--color-bg-page, #0a0a0a)' }} />}>
          <WorkspaceGallery
            onWorkspaceSelect={handleWorkspaceSelect}
            prefetchThreads={prefetchThreads}
          />
        </Suspense>
      );
    }
  }

  // A `/chat/t/:threadId` lookup that is still running, or that failed, owns
  // the pane: without one the route has no workspace to build a view from and
  // would paint an empty frame. The URL is never rewritten for either.
  const threadPendingContent = threadId && threadPending ? (
    <div
      style={{
        position: 'absolute', inset: 0, zIndex: 9, display: 'flex', alignItems: 'center',
        justifyContent: 'center', backgroundColor: 'var(--color-bg-page)',
      }}
    >
      <Loader size={14} label={t('chat.routeMissing.checking')} />
    </div>
  ) : null;

  const threadFailureContent = threadId && threadFailure ? (
    <div style={{ position: 'absolute', inset: 0, zIndex: 10 }}>
      <RouteNotFound
        testId="thread-route-missing"
        descriptionKey={
          threadFailure === 'not-found'
            ? 'chat.routeMissing.threadDescription'
            : 'chat.routeMissing.unavailable'
        }
        onRetry={threadFailure === 'unavailable' ? () => { void threadLookup.refetch(); } : undefined}
        retrying={threadLookup.isFetching}
      />
    </div>
  ) : null;

  // Access denied overlay (shown on top of everything)
  const accessDeniedContent = threadId && accessDenied ? (
    <div style={{ position: 'absolute', inset: 0, zIndex: 10, display: 'flex', flexDirection: 'column', alignItems: 'center', justifyContent: 'center', height: '100%', gap: 12, color: 'var(--color-text-secondary)', padding: 24, backgroundColor: 'var(--color-bg-page)' }}>
      <svg width="48" height="48" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round" style={{ opacity: 0.5 }}>
        <rect x="3" y="11" width="18" height="11" rx="2" ry="2" />
        <path d="M7 11V7a5 5 0 0 1 10 0v4" />
      </svg>
      <div style={{ fontSize: '1rem', fontWeight: 500, color: 'var(--color-text-primary)' }}>{t('chat.accessDeniedTitle')}</div>
      <div style={{ fontSize: '0.875rem' }}>{t('chat.accessDeniedDesc')}</div>
      <button
        onClick={() => navigate('/chat', { replace: true })}
        style={{ marginTop: 8, padding: '8px 20px', borderRadius: 8, border: '1px solid var(--color-border-default)', background: 'transparent', color: 'var(--color-text-primary)', cursor: 'pointer', fontSize: '0.875rem' }}
      >
        {t('chat.goToChats')}
      </button>
    </div>
  ) : null;

  // Cached ChatView instances — always rendered, visibility toggled via display
  const chatViews = cache.mounted.map(entry => {
    const pending = resolvingRef.current.get(entry.workspaceId);
    // Bridge window: cache.updateKey and navigate commit in separate renders.
    // In the intermediate render, either the cache is ahead (entry.threadId is new,
    // URL still old) or the URL is ahead (URL is new, entry.threadId still old).
    // Both symmetric branches keep the entry active until both commit.
    const isBridging = !!pending && (
      (pending.oldThreadId === entry.threadId && pending.newThreadId === threadId)
      || (pending.newThreadId === entry.threadId && pending.oldThreadId === threadId)
    );
    const isEntryActive = entry.workspaceId === workspaceId
      && (entry.threadId === threadId || isBridging)
      && !!threadId
      && !accessDenied;
    return (
      <div
        key={entry.instanceId}
        style={{
          display: isEntryActive ? 'flex' : 'none',
          flexDirection: 'column' as const,
          height: '100%',
        }}
      >
        <ChatView
          workspaceId={entry.workspaceId}
          threadId={entry.threadId}
          initialTaskId={isEntryActive ? taskId : entry.initialTaskId}
          onBack={handleBackToThreadGallery}
          workspaceName={entry.workspaceName}
          isActive={isEntryActive}
          warmingState={entry.workspaceId === workspaceId ? warmingState : false}
          onThreadResolved={(oldTid, newTid) => {
            if (import.meta.env.DEV && resolvingRef.current.has(entry.workspaceId)) {
              console.warn('[ChatAgent] overlapping thread resolution for workspace', entry.workspaceId);
            }
            resolvingRef.current.set(entry.workspaceId, { oldThreadId: oldTid, newThreadId: newTid });
            cache.updateKey(
              resolvingKey(entry.workspaceId, oldTid),
              resolvingKey(entry.workspaceId, newTid),
              { threadId: newTid },
            );
          }}
        />
      </div>
    );
  });

  // On mobile, skip AnimatePresence — iOS/Android provide their own page transitions.
  if (isMobile) {
    return (
      <div style={{ height: '100%', position: 'relative' }}>
        {!threadId && galleryContent}
        {chatViews}
        {threadPendingContent}
        {threadFailureContent}
        {accessDeniedContent}
        <ComputersDialogHost currentWorkspaceId={shownWorkspaceId} />
      </div>
    );
  }

  return (
    <div style={{ height: '100%', position: 'relative' }}>
      {/* Gallery views. The outgoing view dissolves over the incoming one in
          a single grid cell (SwapCell), so a switch never passes through an
          empty frame. The first view only appears: it draws in its final
          frame, and a fade on top would only slow it. No
          z-index on this wrapper: it would make it
          a stacking context, and every dialog the gallery opens (sandbox
          settings and the MCP and skill forms inside it) would paint under the
          app sidebar however high its own layer. */}
      <div
        style={{
          position: threadId ? 'absolute' : 'relative',
          height: threadId ? 0 : '100%',
          width: '100%',
          overflow: 'hidden',
        }}
      >
        <SwapCell
          as="div"
          swapKey={threadId ? null : viewKey}
          className="h-full min-h-0 grid-rows-[minmax(0,1fr)]"
          layerClassName="h-full min-h-0"
        >
          {galleryContent}
        </SwapCell>
      </div>
      {/* Cached ChatViews — visibility toggled, never unmounted on thread switch */}
      {chatViews}
      {threadPendingContent}
      {threadFailureContent}
      {accessDeniedContent}
      {/* Computer management and change-spec, opened from the gallery, a
          card's machine line, or a disk warning in any chat. */}
      <ComputersDialogHost currentWorkspaceId={shownWorkspaceId} />
    </div>
  );
}

export default ChatAgent;
