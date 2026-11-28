import { beforeEach, describe, expect, it, vi } from 'vitest';
import { fireEvent, screen, waitFor } from '@testing-library/react';

import { renderWithProviders } from '@/test/utils';

// The managed-apps section is feature-gated; this file renders it as configured
// by default, and turns the flag off to cover the "no upstream" copy.
vi.mock('@/hooks/useFeatures', () => ({ useFeatureEnabled: vi.fn(() => true) }));

vi.mock('../hooks', () => ({
  useConnectedApps: vi.fn(),
  useSaveComposioKey: vi.fn(),
  useConnectConnectedApp: vi.fn(),
  useDisconnectConnectedAccount: vi.fn(),
}));

import { useFeatureEnabled } from '@/hooks/useFeatures';

import {
  useConnectedApps,
  useConnectConnectedApp,
  useDisconnectConnectedAccount,
  useSaveComposioKey,
} from '../hooks';
import { AppsList } from '../AppsList';

const status = (overrides: Record<string, unknown> = {}) => ({
  data: {
    configured: true,
    using_deployment_key: false,
    apps: [
      {
        slug: 'github',
        name: 'GitHub',
        description: 'Issues, pull requests and code',
        logo: null,
        categories: ['Developer tools'],
        connected: false,
        accounts: [],
      },
      {
        slug: 'gmail',
        name: 'Gmail',
        description: 'Read and send email',
        logo: null,
        categories: [],
        connected: true,
        accounts: [{ id: 'ca-1', alias: 'work', status: 'ACTIVE' }],
      },
    ],
    ...overrides,
  },
  isLoading: false,
  isError: false,
  isFetching: false,
  error: null,
  refetch: vi.fn(),
});

const asQuery = (value: unknown) => value as never;
const saveMutate = vi.fn();
const connectMutate = vi.fn();
const disconnectMutate = vi.fn();

beforeEach(() => {
  saveMutate.mockReset();
  connectMutate.mockReset();
  disconnectMutate.mockReset();
  vi.mocked(useFeatureEnabled).mockReturnValue(true);
  vi.mocked(useConnectedApps).mockReturnValue(asQuery(status()));
  vi.mocked(useSaveComposioKey).mockReturnValue(
    asQuery({ mutateAsync: saveMutate, isPending: false }),
  );
  vi.mocked(useConnectConnectedApp).mockReturnValue(
    asQuery({ mutate: connectMutate, isPending: false }),
  );
  vi.mocked(useDisconnectConnectedAccount).mockReturnValue(
    asQuery({ mutate: disconnectMutate, isPending: false }),
  );
});

// The section body alone. The page frame and the section title are the
// container's, and `AppsContainer.test.tsx` renders the whole page and asserts
// the headings for both sections — that is where the title is covered, because
// this file never mounts `SectionPage`/`PageHeader`.
describe('/apps managed apps section', () => {
  it('draws connected accounts and starts a connection', async () => {
    renderWithProviders(<AppsList />);

    expect(screen.getByText('Connected')).toBeInTheDocument();
    expect(screen.getByText('work')).toBeInTheDocument();

    fireEvent.click(screen.getAllByRole('button', { name: 'Connect' })[0]);
    await waitFor(() => expect(connectMutate).toHaveBeenCalled());
    expect(connectMutate.mock.calls[0][0]).toEqual({ slug: 'github' });
  });

  it('disconnects one account without touching the others', () => {
    renderWithProviders(<AppsList />);
    fireEvent.click(screen.getByRole('button', { name: 'Disconnect work' }));
    expect(disconnectMutate).toHaveBeenCalledWith('ca-1', expect.anything());
  });

  it('asks for a project key before it shows the catalog', async () => {
    vi.mocked(useConnectedApps).mockReturnValue(
      asQuery(status({ configured: false, apps: [] })),
    );
    saveMutate.mockResolvedValue({ configured: true, apps: [] });
    renderWithProviders(<AppsList />);

    expect(screen.queryByText('GitHub')).not.toBeInTheDocument();
    fireEvent.change(screen.getByPlaceholderText('ak_...'), {
      target: { value: 'ak_live' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Save key' }));
    await waitFor(() => expect(saveMutate).toHaveBeenCalledWith('ak_live'));
  });

  // Issue #37: with no upstream the flag is off, and the section must name the
  // variable an operator has to set rather than settle for a bare "not enabled".
  it('names the missing upstream when the deployment has none', () => {
    vi.mocked(useFeatureEnabled).mockReturnValue(false);
    renderWithProviders(<AppsList />);

    expect(screen.getByTestId('feature-off')).toBeInTheDocument();
    expect(screen.getByText(/ROOSTBOT_CONNECTED_APPS_BASE_URL/)).toBeInTheDocument();
    expect(screen.queryByText('GitHub')).not.toBeInTheDocument();
    expect(screen.queryByPlaceholderText('ak_...')).not.toBeInTheDocument();
  });
});
