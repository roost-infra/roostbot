// @vitest-environment jsdom
/**
 * The vault page end to end, against a stubbed API: an empty vault is an
 * invitation rather than an error, a listed vault draws its tree, and a note
 * opens at an address (so a wiki link is an ordinary in-app link).
 */
import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, screen, waitFor } from '@testing-library/react';

import '@/test/domEnv';
import i18n, { initI18n } from '@/i18n';
import enUS from '@/locales/en-US.json';
import zhCN from '@/locales/zh-CN.json';
import { renderWithProviders } from '@/test/utils';
import type { VaultListing, VaultNoteDetail } from '../utils/api';

const api = vi.hoisted(() => ({
  listVaultNotes: vi.fn<() => Promise<VaultListing>>(),
  readVaultNote: vi.fn<(path: string) => Promise<VaultNoteDetail>>(),
  searchVault: vi.fn(),
}));

vi.mock('../utils/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../utils/api')>();
  return {
    ...actual,
    listVaultNotes: api.listVaultNotes,
    readVaultNote: api.readVaultNote,
    searchVault: api.searchVault,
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
  api.searchVault.mockResolvedValue({ items: [] });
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

    await waitFor(() => expect(api.searchVault).toHaveBeenCalledWith('命中'));
    expect(await screen.findByText('…命中…')).toBeInTheDocument();
  });
});
