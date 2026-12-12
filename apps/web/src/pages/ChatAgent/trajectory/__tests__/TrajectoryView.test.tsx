// @vitest-environment jsdom
import '@/test/domEnv';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { renderWithProviders } from '@/test/utils';
import i18n from '@/i18n';
import { storedItem } from '@/lib/roostbot/__tests__/fixtures';
import { fetchThreadHistory } from '../../utils/api/messages';
import { publishTrajectoryFrame, resetTrajectoryLiveForTests } from '../liveBus';
import { TrajectoryView } from '../TrajectoryView';

vi.mock('../../utils/api/messages', () => ({
  fetchThreadHistory: vi.fn(),
}));

const fetchHistory = vi.mocked(fetchThreadHistory);

const history = [
  storedItem(1, 'user_message', { text: 'plot the curve' }, { id: 'u1', turn_id: 'turn-1' }),
  storedItem(2, 'agent_message', { text: 'drawing it' }, { id: 'a1', turn_id: 'turn-1' }),
  storedItem(3, 'tool_call', { call_id: 'call-1', name: 'bash', args: { cmd: 'ls' } }, { id: 'tc1', turn_id: 'turn-1', status: 'started' }),
];

describe('TrajectoryView', () => {
  beforeEach(async () => {
    await i18n.changeLanguage('en-US');
    resetTrajectoryLiveForTests();
    fetchHistory.mockReset();
    fetchHistory.mockResolvedValue({ items: history, next_cursor: null, prev_cursor: null });
  });

  it('shows the ledger and leaves an in-progress call without a duration', async () => {
    renderWithProviders(<TrajectoryView threadId="thread-1" />);
    expect(await screen.findByText('plot the curve')).toBeInTheDocument();
    expect(screen.getByText('Turn 1')).toBeInTheDocument();
    expect(screen.getByText('bash')).toBeInTheDocument();
    const running = screen.getByRole('option', { name: /bash/ });
    expect(running).toHaveAttribute('data-in-progress');
    expect(running).not.toHaveAttribute('data-duration');
    expect(screen.getByText('No recorded times. Markers follow record order and have no duration.')).toBeInTheDocument();
  });

  it('opens the inspector with blank timing and the recorded text', async () => {
    const user = userEvent.setup();
    renderWithProviders(<TrajectoryView threadId="thread-1" />);
    await screen.findByText('drawing it');
    await user.click(screen.getByRole('option', { name: /drawing it/ }));
    expect(screen.getByRole('complementary', { name: 'Record' })).toHaveTextContent('drawing it');
    expect(screen.getAllByText('Not recorded').length).toBeGreaterThan(0);
    expect(screen.getByRole('complementary', { name: 'Record' })).not.toHaveTextContent(/^\d+ms$/m);
  });

  it('follows a live delta from the event stream the chat already reads', async () => {
    fetchHistory.mockResolvedValue({ items: [], next_cursor: null, prev_cursor: null });
    renderWithProviders(<TrajectoryView threadId="thread-1" />);
    await waitFor(() => expect(fetchHistory).toHaveBeenCalled());
    act(() => {
      publishTrajectoryFrame({
        thread_id: 'thread-1',
        run_id: 'run-1',
        seq: 1,
        type: 'item_started',
        event: 'item_started',
        item: { id: 'a-live', turn_id: 'turn-9', status: 'started', type: 'agent_message', text: '' },
      });
      publishTrajectoryFrame({
        thread_id: 'thread-1',
        run_id: 'run-1',
        seq: 2,
        type: 'item_delta',
        event: 'item_delta',
        item_id: 'a-live',
        delta: 'streaming',
        kind: 'agent_message',
      });
    });
    expect(await screen.findByText('streaming')).toBeInTheDocument();
    const row = screen.getByRole('option', { name: /streaming/ });
    expect(row).toHaveAttribute('data-in-progress');
    expect(row).not.toHaveAttribute('data-duration');
  });
});
