// @vitest-environment jsdom
/**
 * `GET /threads/{id}/share` used to answer 404 for a thread that was never
 * shared. That is the normal state, not a failure: the header and the share
 * panel must read it as "not shared" — no error copy, no retry button, no
 * toast. The backend is moving to a 200 `{share: null}`, which means the same
 * thing, so both shapes are pinned here.
 */
import '@/test/domEnv';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { Mock } from 'vitest';
import { render, screen, waitFor } from '@testing-library/react';
import { QueryClientProvider } from '@tanstack/react-query';
import { MemoryRouter } from 'react-router';
import { createTestQueryClient } from '@/test/utils';

vi.mock('@/api/client', () => ({
  api: {
    defaults: { baseURL: '' },
    get: vi.fn(),
    post: vi.fn(),
    put: vi.fn(),
    delete: vi.fn(),
  },
}));

import { api } from '@/api/client';
import { getThreadShareStatus } from '../../utils/api/threads';
import { ThreadSharePanel } from '../ThreadSharePanel';

const mockGet = api.get as Mock;
const THREAD = '01a21dba-3a2c-73c2-affa-e136f329e36e';

beforeEach(() => {
  vi.clearAllMocks();
});

describe('getThreadShareStatus "never shared" answers', () => {
  it('a 404 is the empty status, not an error', async () => {
    mockGet.mockRejectedValue(Object.assign(new Error('Not Found'), { status: 404 }));

    await expect(getThreadShareStatus(THREAD)).resolves.toMatchObject({
      is_shared: false,
      share_token: '',
      share_url: '',
    });
  });

  it('a 200 `{share: null}` is the same empty status', async () => {
    mockGet.mockResolvedValue({ data: { share: null } });

    await expect(getThreadShareStatus(THREAD)).resolves.toMatchObject({ is_shared: false });
  });

  it('a shared thread still reports its token', async () => {
    mockGet.mockResolvedValue({
      data: { is_shared: true, share_token: 'tok', share_url: '/s/tok', permissions: {} },
    });

    await expect(getThreadShareStatus(THREAD)).resolves.toMatchObject({
      is_shared: true,
      share_token: 'tok',
    });
  });

  it('other failures are still errors', async () => {
    mockGet.mockRejectedValue(Object.assign(new Error('Boom'), { status: 500 }));

    await expect(getThreadShareStatus(THREAD)).rejects.toThrow('Boom');
  });
});

describe('ThreadSharePanel on a 404 status', () => {
  it('shows the off state instead of the load-failure copy', async () => {
    mockGet.mockRejectedValue(Object.assign(new Error('Not Found'), { status: 404 }));
    const client = createTestQueryClient();

    render(
      <QueryClientProvider client={client}>
        <MemoryRouter>
          <ThreadSharePanel threadId={THREAD} />
        </MemoryRouter>
      </QueryClientProvider>,
    );

    await waitFor(() => expect(screen.getByRole('switch')).toHaveAttribute('aria-checked', 'false'));
    // Real failure copy, not the "never shared" off state.
    expect(screen.queryByText("Couldn't load the sharing settings.")).not.toBeInTheDocument();
  });
});
