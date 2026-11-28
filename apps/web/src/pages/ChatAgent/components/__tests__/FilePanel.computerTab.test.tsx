// @vitest-environment jsdom
/**
 * The Computer tab is the machine's desktop. It is separate from Browser, and
 * it is absent when the workspace has no computer or the computer has no desktop.
 */
import '@/test/domEnv';
import type { ComponentProps } from 'react';
import { describe, it, expect, vi, beforeAll, beforeEach, afterEach } from 'vitest';
import { cleanup, screen, fireEvent, within } from '@testing-library/react';
import i18n, { initI18n } from '@/i18n';
import enUS from '@/locales/en-US.json';
import zhCN from '@/locales/zh-CN.json';
import { renderWithProviders } from '@/test/utils';

import { computerTabPhase } from '../filePanel/ComputerTab';

vi.mock('@/pages/ChatAgent/utils/api', async (importOriginal) => {
  const orig = await importOriginal<Record<string, unknown>>();
  return {
    ...orig,
    readWorkspaceFile: vi.fn(async () => ({ content: '# Notes', mime: 'text/markdown', truncated: false })),
    readWorkspaceFileFull: vi.fn(async () => ({ content: '# Notes' })),
    writeWorkspaceFile: vi.fn(async () => ({})),
    downloadWorkspaceFileAsArrayBuffer: vi.fn(),
    triggerFileDownload: vi.fn(),
    resolveWorkspaceFile: vi.fn(),
    getPreviewUrl: vi.fn(async () => ({ url: 'https://example.test/' })),
  };
});
vi.mock('@/pages/ChatAgent/hooks/useBrowserHere', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/pages/ChatAgent/hooks/useBrowserHere')>()),
  useBrowserHere: () => true,
  useBrowserGone: () => false,
}));
let workspaceComputerId: string | null = 'c1';
vi.mock('@/hooks/useWorkspace', () => ({
  useWorkspace: () => ({ data: { status: 'running', name: 'ws', computer_id: workspaceComputerId } }),
}));

let computer: {
  computer_id: string;
  kind: string;
  name: string;
  status: string;
  desktop_state?: 'off' | 'starting' | 'ready' | 'error' | null;
  desktop_transport?: 'screenshot' | null;
} | null = null;

vi.mock('@/pages/ChatAgent/hooks/useComputers', async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  useComputer: (id: string | null) => ({
    data: id ? computer : null,
    isSuccess: true,
    isError: false,
  }),
}));
vi.mock('@/contexts/ThemeContext', () => ({ useTheme: () => ({ theme: 'dark' }) }));
vi.mock('@/pages/ChatAgent/components/FilePanelMemo', () => ({
  memoMimeForName: () => null,
  useAddToMemo: () => vi.fn(),
  useWorkspaceMemoIndex: () => new Map(),
  useMemoStaleCheck: () => ({ status: null, sandboxText: null, refresh: () => {} }),
  MemoStaleBanner: () => null,
  MemoDiffModal: () => null,
}));
vi.mock('@/pages/ChatAgent/components/SandboxSettingsPanel', () => ({ SandboxSettingsContent: () => null }));
vi.mock('@/pages/MarketView/components/MarketChartSurface', () => ({
  MarketChartSurface: () => <div data-testid="chart-surface" />,
}));
vi.mock('@/pages/Computers/useDesktopSession', () => ({
  useDesktopSession: () => ({
    state: { status: 'idle' },
    vnc: { current: null },
    picture: { current: null },
    connect: vi.fn(),
    disconnect: vi.fn(),
  }),
}));

import FilePanel from '@/pages/ChatAgent/components/FilePanel';
import { BrowserViewSession } from '@/pages/ChatAgent/components/filePanel/browserStream';

const panel = (target: ComponentProps<typeof FilePanel>['target'] = null) => (
  <FilePanel workspaceId="ws" threadId="thread-1" onClose={() => {}} files={['notes.md']} target={target} browserView={new BrowserViewSession()} />
);

function machine(over: Partial<NonNullable<typeof computer>>): NonNullable<typeof computer> {
  return {
    computer_id: 'c1',
    kind: 'daytona',
    name: 'Mine',
    status: 'stopped',
    desktop_state: 'off',
    desktop_transport: null,
    ...over,
  };
}

beforeAll(async () => {
  await initI18n({
    'en-US': { translation: enUS },
    'zh-CN': { translation: zhCN },
  });
  await i18n.changeLanguage('en-US');
});

beforeEach(() => {
  localStorage.clear();
  workspaceComputerId = 'c1';
  computer = machine({});
});

afterEach(() => {
  cleanup();
});

describe('computerTabPhase', () => {
  it('offers the tab for off, starting and ready, and hides every other state', () => {
    expect(computerTabPhase({ desktop_state: 'off' })).toBe('off');
    expect(computerTabPhase({ desktop_state: 'starting' })).toBe('starting');
    expect(computerTabPhase({ desktop_state: 'ready' })).toBe('ready');
    expect(computerTabPhase({ desktop_state: 'error' })).toBeNull();
    expect(computerTabPhase({ desktop_state: null })).toBeNull();
    expect(computerTabPhase(null)).toBeNull();
    expect(computerTabPhase(undefined)).toBeNull();
  });
});

describe('FilePanel computer tab', () => {
  it('shows a Computer launcher beside Browser, and a stopped desktop offers Wake', async () => {
    renderWithProviders(panel());

    expect(screen.getByRole('button', { name: 'Computer' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Browser' })).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'Computer' }));
    const tablist = await screen.findByRole('tablist');
    expect(within(tablist).getByRole('tab', { name: 'Computer' })).toBeTruthy();
    expect(screen.getByRole('button', { name: 'Wake' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Take control' })).toBeNull();
  });

  it('shows a starting desktop without a takeover button', () => {
    computer = machine({ status: 'starting', desktop_state: 'starting', desktop_transport: 'screenshot' });
    renderWithProviders(panel());
    fireEvent.click(screen.getByRole('button', { name: 'Computer' }));
    expect(screen.getByText('Starting the desktop')).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Wake' })).toBeNull();
    expect(screen.queryByRole('button', { name: 'Take control' })).toBeNull();
  });

  it('previews a ready desktop and offers takeover', () => {
    computer = machine({ status: 'running', desktop_state: 'ready', desktop_transport: 'screenshot' });
    renderWithProviders(panel());
    fireEvent.click(screen.getByRole('button', { name: 'Computer' }));
    expect(screen.getByRole('button', { name: 'Take control' })).toBeTruthy();
    expect(screen.queryByRole('button', { name: 'Wake' })).toBeNull();
  });

  it('hides the tab when the computer has no desktop', () => {
    computer = machine({ status: 'running', desktop_state: null, desktop_transport: null });
    renderWithProviders(panel());
    expect(screen.queryByRole('button', { name: 'Computer' })).toBeNull();
    expect(screen.getByRole('button', { name: 'Browser' })).toBeTruthy();
  });

  it('hides the tab when the workspace has no computer', () => {
    workspaceComputerId = null;
    computer = null;
    renderWithProviders(panel());
    expect(screen.queryByRole('button', { name: 'Computer' })).toBeNull();
  });
});
