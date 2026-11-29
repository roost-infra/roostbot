import { Suspense, useEffect, type ReactNode } from 'react';
import { Routes, Route, Navigate, useLocation } from 'react-router';
import PageLoading from '@/components/PageLoading/PageLoading';
import { useIsMobile } from '@/hooks/useIsMobile';
import { useSyncUserLocale } from '@/hooks/useSyncUserLocale';
import { ContextOverflowPill } from '@/components/ui/ContextOverflowPill';
import { PluginPageHost } from '@/plugins/PluginPageHost';
import { MarketRedirect } from './MarketRedirect';
import NetworkBanner from '@/components/NetworkBanner/NetworkBanner';
import { StaleBuildBoundary } from '@/components/StaleBuildBoundary';
import { lazyWithMotion, preloadableLazy } from '@/lib/lazyWithMotion';
import type { AppSection } from '@/lib/appRoutes';
import { DETAIL_KIND_TAB, parseDetail } from '@/pages/Plugins/utils/detailParam';
import { PLUGINS_PATH, relocatedHref } from '@/pages/Plugins/utils/routes';

type RouteSection = AppSection;


// Chunk thunks shared by the lazy components and preloadRouteChunk — import()
// is deduped by the module system, so a preload and the lazy mount share one
// network fetch. Keyed by every section `APP_SECTIONS` names, so a link the
// chat routes in place always has a page here.
const routeChunks = {
  dashboard: () => import('../../pages/Dashboard/Dashboard'),
  research: () => import('../../pages/Research/QuarterResearch'),
  chat: () => import('../../pages/ChatAgent/ChatAgent'),
  computers: () => import('../../pages/Computers/Computers'),
  rooms: () => import('../../pages/Rooms/Rooms'),
  market: () => import('../../pages/MarketView/MarketView'),
  news: () => import('../../pages/Detail/NewsDetailPage'),
  automations: () => import('../../pages/Automations/Automations'),
  orders: () => import('../../pages/Orders/Orders'),
  knowledge: () => import('../../pages/Knowledge/Knowledge'),
  plugins: () => import('../../pages/Plugins/Plugins'),
  store: () => import('../../pages/Store/Store'),
  apps: () => import('../../pages/Apps/Apps'),
  settings: () => import('../../pages/Settings/Settings'),
  // Alias so preloading /connectors (the legacy path) warms the right chunk.
  connectors: () => import('../../pages/Plugins/Plugins'),
} satisfies Record<RouteSection, () => Promise<unknown>>;

const Dashboard = lazyWithMotion(routeChunks.dashboard);
const QuarterResearch = preloadableLazy(routeChunks.research);
const ChatAgent = lazyWithMotion(routeChunks.chat);
const Computers = lazyWithMotion(routeChunks.computers);
// The Rooms page animates nothing, so it skips the framer download.
const Rooms = preloadableLazy(routeChunks.rooms);
const MarketView = lazyWithMotion(routeChunks.market);
// Animates nothing, so it skips the framer download (see lib/lazyWithMotion).
const NewsDetailPage = preloadableLazy(routeChunks.news);
const Automations = lazyWithMotion(routeChunks.automations);
const Orders = lazyWithMotion(routeChunks.orders);
// The vault animates nothing of its own, so it skips the framer download.
const Knowledge = preloadableLazy(routeChunks.knowledge);
const Plugins = lazyWithMotion(routeChunks.plugins);
// The store page animates nothing of its own, so it skips the framer download.
const Store = preloadableLazy(routeChunks.store);
const Apps = preloadableLazy(routeChunks.apps);
const Settings = lazyWithMotion(routeChunks.settings);

// What a preload warms for each section: the page itself, not only its chunk,
// so a page warmed ahead renders on its first mount rather than behind the
// pane's spinner (see lib/lazyWithMotion).
const routePreloads = {
  dashboard: Dashboard.preload,
  research: QuarterResearch.preload,
  chat: ChatAgent.preload,
  computers: Computers.preload,
  rooms: Rooms.preload,
  market: MarketView.preload,
  news: NewsDetailPage.preload,
  automations: Automations.preload,
  orders: Orders.preload,
  knowledge: Knowledge.preload,
  plugins: Plugins.preload,
  store: Store.preload,
  apps: Apps.preload,
  settings: Settings.preload,
  connectors: Plugins.preload,
} satisfies Record<RouteSection, () => Promise<unknown>>;

/** Start downloading the chunk for `pathname` without rendering it, so the
 * shell can warm the target route while the /users/me gate is still
 * resolving instead of serializing the two network legs. Unknown segments
 * warm the dashboard chunk (the catch-all redirect's target). */
export function preloadRouteChunk(pathname: string): void {
  const chunkFor: Record<string, () => Promise<unknown>> = routePreloads;
  const segment = pathname.split('/')[1] || 'dashboard';
  // Swallowed on purpose, but it must be caught: a deploy deletes the previous
  // build's chunks, so this rejects routinely for a stale tab, and an unhandled
  // rejection is noise that hides real ones. The failure still surfaces — Vite
  // fires vite:preloadError (index.html reports it), and React.lazy retries the
  // same import at mount, where StaleBuildBoundary catches it.
  void (chunkFor[segment] ?? routePreloads.dashboard)().catch(() => {});
}

// Warmed in the order the rail lists them, the likeliest next stops first.
const WARM_ORDER = ['dashboard', 'chat', 'knowledge', 'rooms', 'market', 'automations', 'plugins', 'store', 'apps', 'settings', 'orders', 'news'] as const satisfies readonly AppSection[];
const WARM_IDLE_TIMEOUT_MS = 2000;

/** Warms every section's chunk once the shell is idle, one at a time so none
 * competes with what the page in view is still loading. A section's first
 * visit then renders at once: its keyed Suspense mounts fresh, with nothing of
 * its own to hold, so a chunk still in flight showed the pane's loader. */
function useWarmSections(enabled: boolean): void {
  useEffect(() => {
    if (!enabled) return;
    let cancelled = false;
    let cancelWait = () => {};
    const whenIdle = (run: () => void) => {
      if (typeof window.requestIdleCallback === 'function') {
        const id = window.requestIdleCallback(run, { timeout: WARM_IDLE_TIMEOUT_MS });
        cancelWait = () => window.cancelIdleCallback(id);
      } else {
        const id = window.setTimeout(run, WARM_IDLE_TIMEOUT_MS);
        cancelWait = () => window.clearTimeout(id);
      }
    };
    const warm = (i: number) => {
      if (cancelled || i >= WARM_ORDER.length) return;
      // A failed warm is the mount's to retry (see preloadRouteChunk).
      void routePreloads[WARM_ORDER[i]]()
        .catch(() => {})
        .then(() => whenIdle(() => warm(i + 1)));
    };
    whenIdle(() => warm(0));
    return () => {
      cancelled = true;
      cancelWait();
    };
  }, [enabled]);
}

/** Permanent alias for the pre-rename Connectors page. Keeps search + hash:
 * OAuth `return_to` values persisted before the rename (Redis ConnectState,
 * 600s TTL) still land on `/connectors?mcp_connected=…` and must reach the
 * page that renders the toast — which is `/apps` since the connectors section
 * moved there. One hop, not two: pointing it at `/plugins` would leave the
 * app shell's other redirect to finish the job, and an alias that needs a
 * second alias is a loop waiting to happen the day the tab stops matching. */
export function LegacyConnectorsRedirect() {
  const { search, hash } = useLocation();
  // No tab was the old Connectors page's own list, so the connectors section
  // is the default rather than a last resort — but an explicit tab still wins,
  // since the alias was reachable with one.
  //
  // The fallback is this page's own path with `search` appended as text, not
  // rebuilt from params: a section that already belongs to `/plugins` keeps
  // everything it carried. Round-tripping through `URLSearchParams` would
  // re-encode it — `detail=skill:ledger` comes back as `skill%3Aledger` — and
  // dropping the search entirely (the old fallback) lost the section, the
  // detail and the search along with it.
  const to = relocatedHref(search, { defaultSection: 'mcp' }) ?? `${PLUGINS_PATH}${search}`;
  return <Navigate to={`${to}${hash}`} replace />;
}

/**
 * The connectors section is hosted by `/apps` now, so a `/plugins` link that
 * resolves to it is taken there rather than answered with a tab this page no
 * longer renders.
 *
 * What "resolves to it" covers is the point: not only `?tab=mcp`, but the old
 * `?tab=servers` spelling and a bare `?detail=server:NAME`, which names its
 * section through its kind and nothing else. All three go through the same
 * normalisation the page's own section reader uses, so a link the reader would
 * have resolved to a section this page does not host is exactly what is
 * redirected, and no hand-written tab comparison can fall out of step with it.
 *
 * Every other location renders `children` — the page itself — in place, so a
 * section this page *does* host is served with no second hop and no URL
 * rewrite. A redirect that returned null and hoped another route would match
 * would leave the two racing, which is not a thing to leave to a router.
 *
 * `replace`, and search and hash carried whole: these are bookmarks and OAuth
 * returns, and the user should not have to press Back through a hop they never
 * asked for.
 */
export function LegacyMcpTabRedirect({ children }: { children?: ReactNode }) {
  const { search, hash } = useLocation();
  const detail = parseDetail(new URLSearchParams(search));
  const to = relocatedHref(search, {
    impliedSection: detail && DETAIL_KIND_TAB[detail.kind],
  });
  return to ? <Navigate to={`${to}${hash}`} replace /> : <>{children}</>;
}

function Main() {
  const location = useLocation();
  const isMobile = useIsMobile();
  useSyncUserLocale();
  // Key by top-level path segment so /chat sub-routes share a key (no re-animation)
  const pageKey = location.pathname.split('/')[1] || 'dashboard';
  // Background route downloads compete with the desktop on slower connections.
  useWarmSections(pageKey !== 'computers');

  // A chunk a deploy deleted rejects rather than stays pending, so Suspense
  // hands the throw straight up; without a boundary it reaches the root and
  // takes the sidebar with it, and the pane's spinner hangs forever.
  //
  // Inside Suspense, not around it, even though both placements catch the
  // rejection (pinned in src/lib/__tests__/staleBuild.test.tsx). The boundary is keyed by
  // route so navigating away from a dead chunk clears the error, and a key on
  // the outside remounts Suspense along with it. Desktop already remounts this
  // subtree through the keyed fade wrapper, but mobile renders it directly, and a
  // freshly mounted Suspense boundary has no previous content to hold — so it
  // must show its fallback, and with the router's transition-wrapped updates
  // every first navigation to a route flashed the pane spinner where it used to
  // switch in place.
  const routes = (
    <Suspense fallback={<PageLoading variant="pane" />}>
      <StaleBuildBoundary key={pageKey} variant="pane">
        <Routes location={location}>
          <Route path="/dashboard" element={<Dashboard />} />
          <Route path="/research/:symbol" element={<QuarterResearch />} />
          <Route path="/chat" element={<ChatAgent />} />
          <Route path="/computers" element={<Computers />} />
          <Route path="/computers/:computerId/desktop" element={<Computers />} />
          <Route path="/chat/t/:threadId/:taskId" element={<ChatAgent />} />
          <Route path="/chat/t/:threadId" element={<ChatAgent />} />
          <Route path="/chat/:workspaceId" element={<ChatAgent />} />
          <Route path="/rooms" element={<Rooms />} />
          <Route path="/market" element={<MarketRedirect />} />
          <Route path="/p/:pluginId/*" element={<PluginPageHost />} />
          <Route path="/automations" element={<Automations />} />
          <Route path="/orders" element={<Orders />} />
          <Route path="/knowledge" element={<Knowledge />} />
          <Route
            path="/plugins"
            element={
              <LegacyMcpTabRedirect>
                <Plugins />
              </LegacyMcpTabRedirect>
            }
          />
          <Route path="/store" element={<Store />} />
          <Route path="/apps" element={<Apps />} />
          <Route path="/connectors" element={<LegacyConnectorsRedirect />} />
          <Route path="/settings" element={<Settings />} />
          <Route path="/news/:id" element={<NewsDetailPage />} />
          <Route path="*" element={<Navigate to="/dashboard" replace />} />
        </Routes>
      </StaleBuildBoundary>
    </Suspense>
  );

  // On mobile, skip the fade: instant page switches feel snappier. The
  // wrapper is not cosmetic symmetry with the desktop branch below: it carries
  // the same `minHeight: 0`, which is the only thing that lets the route shrink
  // when the banner takes part of the column. Without it a route root pinned
  // with `min-height: 100%` (the dashboard) keeps the full column height and
  // its last banner's-worth of scroll area slides under the bottom tab bar —
  // invisible to an `.app-main` overflow check, because `.app-main` reserves
  // exactly that strip as padding for the tab bar. It must also stay a flex
  // column: the mobile dashboard is `height: auto` and relies on being a flex
  // item for its height, so a plain block wrapper would let it grow to its full
  // scroll height instead.
  if (isMobile) {
    return (
      <div className="main" style={{ height: '100%' }}>
        <NetworkBanner />
        <div style={{ display: 'flex', flexDirection: 'column', height: '100%', minHeight: 0 }}>
          {routes}
        </div>
        <ContextOverflowPill />
      </div>
    );
  }

  return (
    <div className="main">
      <NetworkBanner />
      {/* Keyed on the section so a new one mounts fresh. It swaps in at once:
          the page under it draws in its final frame, and a fade over that
          only delays it. */}
      <div
        key={pageKey}
        // `minHeight: 0` is what lets flex actually shrink this when the
        // banner takes part of the column. A flex item defaults to
        // `min-height: auto`, so without it a tall route (the dashboard grid)
        // refuses to go below its min-content height and hangs out of the
        // shell instead. It only sizes THIS wrapper though: a route root that
        // pins itself to the viewport instead of its container overflows the
        // shrunken column by exactly the banner's height (see AGENTS.md).
        style={{ height: '100%', minHeight: 0 }}
      >
        {routes}
      </div>
      <ContextOverflowPill />
    </div>
  );
}

export default Main;
