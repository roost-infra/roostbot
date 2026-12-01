// @vitest-environment jsdom
/**
 * The vault page end to end, against a stubbed API: an empty vault is an
 * invitation rather than an error, a listed vault draws its tree, and a note
 * opens at an address (so a wiki link is an ordinary in-app link).
 */
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, screen, waitFor, within } from '@testing-library/react';

import '@/test/domEnv';
import i18n, { initI18n } from '@/i18n';
import enUS from '@/locales/en-US.json';
import zhCN from '@/locales/zh-CN.json';
import { renderWithProviders } from '@/test/utils';
import type {
  VaultBacklinks,
  VaultGraph,
  VaultListing,
  VaultNoteDetail,
  VaultVersionDetail,
  VaultVersionList,
} from '../utils/api';

const api = vi.hoisted(() => ({
  listVaultNotes: vi.fn<() => Promise<VaultListing>>(),
  readVaultNote: vi.fn<(path: string) => Promise<VaultNoteDetail>>(),
  searchVault: vi.fn(),
  readVaultBacklinks: vi.fn<(path: string) => Promise<VaultBacklinks>>(),
  writeVaultNote: vi.fn<(path: string, text: string) => Promise<VaultNoteDetail>>(),
  deleteVaultNote: vi.fn<(path: string) => Promise<void>>(),
  renameVaultNote: vi.fn<(path: string, next: string) => Promise<VaultNoteDetail>>(),
  readVaultGraph: vi.fn<() => Promise<VaultGraph>>(),
  readVaultVersions: vi.fn<(path: string) => Promise<VaultVersionList>>(),
  readVaultVersion: vi.fn<(path: string, hash: string) => Promise<VaultVersionDetail>>(),
  restoreVaultVersion: vi.fn<(path: string, hash: string) => Promise<VaultNoteDetail>>(),
  exportVault: vi.fn<() => Promise<Blob>>(),
}));

vi.mock('../utils/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../utils/api')>();
  return {
    ...actual,
    listVaultNotes: api.listVaultNotes,
    readVaultNote: api.readVaultNote,
    searchVault: api.searchVault,
    readVaultBacklinks: api.readVaultBacklinks,
    writeVaultNote: api.writeVaultNote,
    deleteVaultNote: api.deleteVaultNote,
    renameVaultNote: api.renameVaultNote,
    readVaultGraph: api.readVaultGraph,
    readVaultVersions: api.readVaultVersions,
    readVaultVersion: api.readVaultVersion,
    restoreVaultVersion: api.restoreVaultVersion,
    exportVault: api.exportVault,
  };
});

// Imported after the mock so the page binds to it.
const { default: Knowledge } = await import('../Knowledge');

function listing(notes: VaultListing['notes']): VaultListing {
  return { root: 'knowledge', path: '', notes };
}

beforeAll(async () => {
  // The repo's vitest setup is not wired into a config yet; hand this file both
  // catalogs so `t()` returns real strings.
  await initI18n({ 'en-US': { translation: enUS }, 'zh-CN': { translation: zhCN } });
  await i18n.changeLanguage('en-US');
});

afterEach(() => {
  cleanup();
});

beforeEach(() => {
  api.listVaultNotes.mockReset();
  api.readVaultNote.mockReset();
  api.searchVault.mockReset();
  api.readVaultBacklinks.mockReset();
  api.writeVaultNote.mockReset();
  api.deleteVaultNote.mockReset();
  api.renameVaultNote.mockReset();
  api.readVaultGraph.mockReset();
  api.readVaultVersions.mockReset();
  api.readVaultVersion.mockReset();
  api.restoreVaultVersion.mockReset();
  api.exportVault.mockReset();
  api.searchVault.mockResolvedValue({ items: [] });
  api.readVaultBacklinks.mockResolvedValue({ path: '', backlinks: [], outlinks: [], tags: [] });
  api.readVaultGraph.mockResolvedValue({ nodes: [], edges: [] });
  api.readVaultVersions.mockResolvedValue({ path: '', versions: [] });
});

describe('/knowledge', () => {
  it('invites the first note into an empty vault instead of reporting an error', async () => {
    api.listVaultNotes.mockResolvedValue(listing([]));
    renderWithProviders(<Knowledge />, { route: '/knowledge' });

    expect(await screen.findByText(/the vault is empty/i)).toBeInTheDocument();
  });

  it('draws the vault tree with folders expanded', async () => {
    api.listVaultNotes.mockResolvedValue(
      listing([
        { path: 'entities', kind: 'dir' },
        { path: 'entities/600519-贵州茅台.md', kind: 'file', title: '贵州茅台', frontmatter: { type: 'entity' } },
        { path: 'README.md', kind: 'file', title: '总览' },
      ]),
    );
    renderWithProviders(<Knowledge />, { route: '/knowledge' });

    // A nested note is reachable without opening its folder first.
    expect(await screen.findByTitle('entities/600519-贵州茅台.md')).toBeInTheDocument();
    expect(screen.getByTitle('README.md')).toBeInTheDocument();
    // Nested lists + disclosure buttons, not an ARIA tree the keyboard cannot
    // actually operate.
    expect(screen.queryByRole('tree')).not.toBeInTheDocument();
    const folder = screen.getByTitle('entities');
    expect(folder).toHaveAttribute('aria-expanded', 'true');
    fireEvent.click(folder);
    expect(folder).toHaveAttribute('aria-expanded', 'false');
    expect(screen.queryByTitle('entities/600519-贵州茅台.md')).not.toBeInTheDocument();
  });

  it('opens a note from its tree row and renders its wiki link as a link', async () => {
    api.listVaultNotes.mockResolvedValue(
      listing([
        { path: 'a.md', kind: 'file', title: '甲', frontmatter: { type: 'note' } },
        { path: 'b.md', kind: 'file', title: '乙' },
      ]),
    );
    api.readVaultNote.mockResolvedValue({
      path: 'a.md',
      title: '甲',
      text: '---\ntype: note\n---\n\n见 [[b|乙]]',
      tags: [],
    });
    renderWithProviders(<Knowledge />, { route: '/knowledge' });

    fireEvent.click(await screen.findByTitle('a.md'));

    expect(await screen.findByRole('heading', { name: '甲' })).toBeInTheDocument();
    expect(screen.getByTitle('a.md')).toHaveAttribute('aria-current', 'true');
    const link = await screen.findByRole('link', { name: '乙' });
    expect(decodeURIComponent(link.getAttribute('href') ?? '')).toContain('b.md');
    // The frontmatter block is drawn as a property, not as the page's first paragraph.
    expect(screen.queryByText('type: note')).not.toBeInTheDocument();
    // The note's kind, read from the tree's frontmatter, is its badge — not a
    // `---` paragraph at the top of the prose.
    expect(screen.getByText('note')).toBeInTheDocument();
  });

  it('opens the search palette on ⌘K and searches what was typed', async () => {
    api.listVaultNotes.mockResolvedValue(listing([{ path: 'a.md', kind: 'file', title: '甲' }]));
    api.searchVault.mockResolvedValue({ items: [{ path: 'a.md', snippet: '…命中…' }] });
    renderWithProviders(<Knowledge />, { route: '/knowledge' });

    fireEvent.keyDown(window, { key: 'k', metaKey: true });
    const input = await screen.findByPlaceholderText(/search the vault/i);
    fireEvent.change(input, { target: { value: '命中' } });

    await waitFor(() => expect(api.searchVault).toHaveBeenCalled());
    const [query, limit, signal] = api.searchVault.mock.calls[0] ?? [];
    expect(query).toBe('命中');
    expect(limit).toBe(30);
    expect(signal).toBeInstanceOf(AbortSignal);
    expect(await screen.findByText('…命中…')).toBeInTheDocument();
  });

  it('debounces search to the last typed word', async () => {
    api.listVaultNotes.mockResolvedValue(listing([{ path: 'a.md', kind: 'file', title: '甲' }]));
    api.searchVault.mockResolvedValue({ items: [] });
    renderWithProviders(<Knowledge />, { route: '/knowledge' });

    fireEvent.keyDown(window, { key: 'k', metaKey: true });
    const input = await screen.findByPlaceholderText(/search the vault/i);
    fireEvent.change(input, { target: { value: '茅' } });
    fireEvent.change(input, { target: { value: '茅台' } });

    await waitFor(() => expect(api.searchVault).toHaveBeenCalledTimes(1), { timeout: 2_000 });
    expect(api.searchVault.mock.calls[0]?.[0]).toBe('茅台');
  });

  it('keeps Tab inside the palette and returns focus to its trigger', async () => {
    api.listVaultNotes.mockResolvedValue(listing([{ path: 'a.md', kind: 'file', title: '甲' }]));
    renderWithProviders(<Knowledge />, { route: '/knowledge' });

    const trigger = screen.getByRole('button', { name: /search the vault/i });
    trigger.focus();
    fireEvent.click(trigger);

    const input = await screen.findByPlaceholderText(/search the vault/i);
    await waitFor(() => expect(input).toHaveFocus());

    // Shift+Tab from the first focusable wraps to the close button, not into
    // the page behind the backdrop.
    fireEvent.keyDown(document, { key: 'Tab', shiftKey: true });
    const close = screen.getByRole('button', { name: /close/i });
    expect(close).toHaveFocus();

    // Tab from the last focusable wraps back to the input.
    fireEvent.keyDown(document, { key: 'Tab' });
    expect(input).toHaveFocus();

    fireEvent.keyDown(document, { key: 'Escape' });
    await waitFor(() => expect(screen.queryByPlaceholderText(/search the vault/i)).not.toBeInTheDocument());
    expect(trigger).toHaveFocus();
  });

  it('renders the note backlinks and can open one', async () => {
    api.listVaultNotes.mockResolvedValue(
      listing([
        { path: 'entities/茅台.md', kind: 'file', title: '茅台' },
        { path: 'daily/2026-11-28.md', kind: 'file', title: '复盘' },
      ]),
    );
    api.readVaultNote.mockImplementation(async (path) => ({
      path,
      title: path.startsWith('daily/') ? '复盘' : '茅台',
      text: '---\ntype: entity\nsymbols: [600519.SH]\ntags: [消费]\n---\n\n正文',
      tags: ['消费'],
    }));
    api.readVaultBacklinks.mockResolvedValue({
      path: 'entities/茅台.md',
      backlinks: [{ path: 'daily/2026-11-28.md', title: '复盘', kind: 'wikilink' }],
      outlinks: [{ path: 'sectors/白酒.md', title: '白酒', kind: 'sector' }],
      tags: ['消费'],
    });
    renderWithProviders(<Knowledge />, { route: '/knowledge?note=entities%2F%E8%8C%85%E5%8F%B0.md' });

    const context = await screen.findByRole('complementary', { name: /links/i });
    expect(await within(context).findByText('复盘')).toBeInTheDocument();
    expect(within(context).getByText('白酒')).toBeInTheDocument();
    expect(api.readVaultBacklinks).toHaveBeenCalledWith('entities/茅台.md');

    fireEvent.click(within(context).getByRole('button', { name: /复盘/ }));
    await waitFor(() => expect(api.readVaultNote).toHaveBeenCalledWith('daily/2026-11-28.md'));
    expect(await screen.findByRole('heading', { name: '复盘' })).toBeInTheDocument();
  });

  it('edits and saves a note, showing frontmatter checks while typing', async () => {
    api.listVaultNotes.mockResolvedValue(
      listing([{ path: 'a.md', kind: 'file', title: '甲', frontmatter: { type: 'entity' } }]),
    );
    api.readVaultNote.mockResolvedValue({
      path: 'a.md',
      title: '甲',
      text: '---\ntype: entity\nsymbols: [600519.SH]\n---\n\n旧正文',
      tags: [],
    });
    api.writeVaultNote.mockImplementation(async (_path, text) => ({
      path: 'a.md',
      title: '甲',
      text,
      tags: [],
    }));
    renderWithProviders(<Knowledge />, { route: '/knowledge' });

    fireEvent.click(await screen.findByTitle('a.md'));
    // The Edit button exists while the note is still loading but is disabled;
    // wait for the prose, which only renders once the read has answered.
    expect(await screen.findByText('旧正文')).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));

    const editor = await screen.findByRole('textbox', { name: /note markdown/i });
    const next = '---\ntype: entity\n---\n\n新正文';
    fireEvent.change(editor, { target: { value: next } });

    // The entity check fires while the symbols list is empty.
    expect(await screen.findByText(/symbols.*is empty/i)).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'Save' }));
    await waitFor(() => expect(api.writeVaultNote).toHaveBeenCalledWith('a.md', next));
    expect(await screen.findByText(/已保存|Saved/)).toBeInTheDocument();
  });

  it('shows a note version and restores it', async () => {
    const hash = 'abc12345deadbeef';
    api.listVaultNotes.mockResolvedValue(listing([{ path: 'a.md', kind: 'file', title: '甲' }]));
    api.readVaultNote.mockResolvedValue({
      path: 'a.md',
      title: '甲',
      text: '---\ntype: note\n---\n\n新正文',
      tags: [],
    });
    api.readVaultVersions.mockResolvedValue({
      path: 'a.md',
      versions: [
        {
          path: 'a.md',
          content_hash: hash,
          title: '甲',
          type: 'note',
          size_bytes: 18,
          created_at: '2026-11-27T10:00:00.000Z',
          actor: 'alice',
        },
      ],
    });
    api.readVaultVersion.mockResolvedValue({
      path: 'a.md',
      content_hash: hash,
      title: '甲',
      type: 'note',
      content: '---\ntype: note\n---\n\n旧正文',
      created_at: '2026-11-27T10:00:00.000Z',
      actor: 'alice',
    });
    api.restoreVaultVersion.mockResolvedValue({
      path: 'a.md',
      title: '甲',
      text: '---\ntype: note\n---\n\n旧正文',
      tags: [],
    });

    renderWithProviders(<Knowledge />, { route: '/knowledge?note=a.md' });
    expect(await screen.findByText('新正文')).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: 'History' }));
    const history = await screen.findByRole('region', { name: 'Version history' });
    fireEvent.click(await within(history).findByRole('button', { name: /abc12345/ }));

    expect(await within(history).findByText(/旧正文/)).toBeInTheDocument();
    fireEvent.click(within(history).getByRole('button', { name: 'Restore this version' }));
    await waitFor(() => expect(api.restoreVaultVersion).toHaveBeenCalledWith('a.md', hash));
    await waitFor(() => expect(screen.queryByRole('region', { name: 'Version history' })).not.toBeInTheDocument());
  });
});
