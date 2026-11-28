// @vitest-environment jsdom
/**
 * `/chat/:workspaceId` is where links written before the `/chat/t/:threadId`
 * route land, and a thread id there used to be answered with a silent
 * `replace` to the gallery — a white frame first, then a history entry that
 * swallowed the way back.
 *
 * These exercise the route as a user does: the workspace lookup 404s, the
 * threads API answers whether the id is a thread, and the URL is corrected
 * (pushed in-app) or stays put behind the missing-state page. The one thing
 * that must never happen again is a second `/workspaces/{thread}` request
 * after the correction.
 */
import React, { useEffect } from 'react';
import { describe, it, expect, vi, beforeAll, afterEach, beforeEach } from 'vitest';
import { act, cleanup, render, screen, waitFor } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { MemoryRouter, Routes, Route, useLocation, useNavigate, type NavigateFunction } from 'react-router';
import i18n, { initI18n } from '@/i18n';
import enUS from '@/locales/en-US.json';
import zhCN from '@/locales/zh-CN.json';
import ChatAgent from '../ChatAgent';

const THREAD = 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa';
const WORKSPACE = '11111111-1111-4111-8111-111111111111';
const MISSING = '00000000-0000-7000-8000-000000000000';

const api = vi.hoisted(() => ({ getWorkspace: vi.fn(), getThread: vi.fn() }));

vi.mock('../utils/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../utils/api')>()),
  getWorkspace: api.getWorkspace,
  getThread: api.getThread,
}));
vi.mock('../components/ChatView', () => ({
  default: (props: { workspaceId: string; threadId: string; isActive: boolean }) => (
    <div
      data-testid="chat-view"
      data-workspace={props.workspaceId}
      data-thread={props.threadId}
      data-active={String(props.isActive)}
    />
  ),
}));
vi.mock('../components/ThreadGallery', () => ({
  default: (props: { workspaceId: string }) => (
    <div data-testid="thread-gallery" data-workspace={props.workspaceId} />
  ),
}));
vi.mock('../components/WorkspaceGallery', () => ({
  default: () => <div data-testid="workspace-gallery" />,
}));
vi.mock('../components/ComputersDialogHost', () => ({ default: () => null }));
vi.mock('../hooks/useComputers', () => ({ useComputerStatusFanout: () => {} }));
vi.mock('../hooks/useWarmWorkspaceSandbox', () => ({ useWarmWorkspaceSandbox: () => false }));
vi.mock('@/lib/threadLifecycle/useActiveThreadPublisher', () => ({ useActiveThreadPublisher: () => {} }));
vi.mock('@/hooks/useIsMobile', () => ({ useIsMobile: () => false }));

const httpError = (status: number) =>
  Object.assign(new Error(`Request failed with status code ${status}`), { response: { status, data: {} } });

let navigate: NavigateFunction;

function LocationProbe() {
  const location = useLocation();
  return <div data-testid="location">{location.pathname}</div>;
}

function NavigateHandle() {
  const nav = useNavigate();
  useEffect(() => {
    navigate = nav;
  });
  return null;
}

function renderApp(initial: string) {
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false, gcTime: 0 } },
  });
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryRouter initialEntries={[initial]}>
        <LocationProbe />
        <NavigateHandle />
        <Routes>
          <Route path="/dashboard" element={<div data-testid="dashboard" />} />
          <Route path="/chat" element={<ChatAgent />} />
          <Route path="/chat/t/:threadId/:taskId" element={<ChatAgent />} />
          <Route path="/chat/t/:threadId" element={<ChatAgent />} />
          <Route path="/chat/:workspaceId" element={<ChatAgent />} />
        </Routes>
      </MemoryRouter>
    </QueryClientProvider>,
  );
}

const location = () => screen.getByTestId('location').textContent;

beforeAll(async () => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  await initI18n({
    'en-US': { translation: enUS },
    'zh-CN': { translation: zhCN },
  });
  await i18n.changeLanguage('en-US');

  if (!window.matchMedia) {
    Object.defineProperty(window, 'matchMedia', {
      configurable: true,
      writable: true,
      value: (query: string) => ({
        matches: false, media: query, onchange: null,
        addListener: () => {}, removeListener: () => {},
        addEventListener: () => {}, removeEventListener: () => {},
        dispatchEvent: () => false,
      }),
    });
  }
  class ObserverMock {
    observe = vi.fn();
    unobserve = vi.fn();
    disconnect = vi.fn();
  }
  window.IntersectionObserver = ObserverMock as unknown as typeof IntersectionObserver;
  window.ResizeObserver = ObserverMock as unknown as typeof ResizeObserver;
  Element.prototype.scrollIntoView = () => {};
});

beforeEach(() => {
  sessionStorage.clear();
  api.getWorkspace.mockReset();
  api.getThread.mockReset();
  api.getWorkspace.mockImplementation((id: string) =>
    id === WORKSPACE
      ? Promise.resolve({ workspace_id: WORKSPACE, name: 'Research', status: 'ready' })
      : Promise.reject(httpError(404)),
  );
  api.getThread.mockImplementation((id: string) =>
    id === THREAD
      ? Promise.resolve({ id: THREAD, thread_id: THREAD, workspace_id: WORKSPACE, title: 'Thread' })
      : Promise.reject(httpError(404)),
  );
});

afterEach(() => {
  cleanup();
});

describe('/chat/:workspaceId when the id is a thread', () => {
  it('corrects a document-entry link to /chat/t/{id} and renders the thread', async () => {
    renderApp(`/chat/${THREAD}`);

    const view = await screen.findByTestId('chat-view');
    expect(view.getAttribute('data-thread')).toBe(THREAD);
    expect(view.getAttribute('data-workspace')).toBe(WORKSPACE);
    await waitFor(() => expect(location()).toBe(`/chat/t/${THREAD}`));

    // One workspace probe (the 404 that triggered the repair), one thread
    // probe, and nothing on the thread route: the navigation state already
    // carries the workspace, so the corrected URL does not look it up again.
    expect(api.getThread).toHaveBeenCalledTimes(1);
    expect(api.getWorkspace).toHaveBeenCalledTimes(1);
    expect(api.getWorkspace).toHaveBeenCalledWith(THREAD);
  });

  it('pushes when the alias was followed inside the app, and Back is not swallowed', async () => {
    renderApp('/chat');
    expect(await screen.findByTestId('workspace-gallery')).toBeTruthy();

    act(() => {
      navigate(`/chat/${THREAD}`);
    });
    await waitFor(() => expect(location()).toBe(`/chat/t/${THREAD}`));
    expect(api.getThread).toHaveBeenCalledTimes(1);
    expect(api.getWorkspace).toHaveBeenCalledTimes(1);

    // Back to the alias: it corrects in place (replace) without probing or
    // requesting its workspace again, so the next Back reaches the gallery.
    act(() => {
      navigate(-1);
    });
    await waitFor(() => expect(location()).toBe(`/chat/t/${THREAD}`));
    expect(api.getThread).toHaveBeenCalledTimes(1);
    expect(api.getWorkspace).toHaveBeenCalledTimes(1);

    act(() => {
      navigate(-1);
    });
    await waitFor(() => expect(location()).toBe('/chat'));
    expect(await screen.findByTestId('workspace-gallery')).toBeTruthy();
  });
});

describe('/chat/:workspaceId when the id names nothing', () => {
  it('renders the missing page and leaves the URL alone', async () => {
    renderApp(`/chat/${MISSING}`);

    expect(await screen.findByTestId('route-not-found')).toBeTruthy();
    expect(screen.getByText('Chat or workspace not found')).toBeTruthy();
    expect(location()).toBe(`/chat/${MISSING}`);
    expect(screen.queryByTestId('thread-gallery')).toBeNull();
    expect(api.getThread).toHaveBeenCalledTimes(1);
    expect(api.getWorkspace).toHaveBeenCalledTimes(1);
  });

  it('offers both ways out', async () => {
    renderApp(`/chat/${MISSING}`);
    await screen.findByTestId('route-not-found');

    act(() => {
      screen.getByRole('button', { name: 'Back to workspaces' }).click();
    });
    await waitFor(() => expect(location()).toBe('/chat'));
    expect(screen.getByTestId('workspace-gallery')).toBeTruthy();
  });

  it('offers the dashboard as the second way out', async () => {
    renderApp(`/chat/${MISSING}`);
    await screen.findByTestId('route-not-found');

    act(() => {
      screen.getByRole('button', { name: 'Go to dashboard' }).click();
    });
    await waitFor(() => expect(location()).toBe('/dashboard'));
    expect(screen.getByTestId('dashboard')).toBeTruthy();
  });
});

describe('/chat/t/:threadId', () => {
  it('renders the missing page on 404 instead of replacing the entry', async () => {
    api.getThread.mockRejectedValue(httpError(404));
    renderApp(`/chat/t/${MISSING}`);

    expect(await screen.findByTestId('thread-route-missing')).toBeTruthy();
    expect(screen.getByText('Chat or workspace not found')).toBeTruthy();
    expect(location()).toBe(`/chat/t/${MISSING}`);
    expect(api.getThread).toHaveBeenCalledTimes(1);
  });

  it('keeps the existing permission surface on 403', async () => {
    api.getThread.mockRejectedValue(httpError(403));
    renderApp(`/chat/t/${THREAD}`);

    expect(await screen.findByText("You don't have access to this conversation")).toBeTruthy();
    expect(screen.queryByTestId('thread-route-missing')).toBeNull();
    expect(location()).toBe(`/chat/t/${THREAD}`);
  });

  it('leaves __default__ alone when its navigation state is gone', async () => {
    renderApp('/chat/t/__default__');
    await waitFor(() => expect(location()).toBe('/chat'));
    expect(api.getThread).not.toHaveBeenCalled();
  });
});
