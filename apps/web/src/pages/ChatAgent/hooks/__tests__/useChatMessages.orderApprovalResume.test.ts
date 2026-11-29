/**
 * A resume that answers an order names the attempt it answers.
 *
 * The server refuses a keyed attempt it was handed no verdict for, so absence
 * is a refusal and never an approval: every keyed request the interrupt raised
 * has to reach `order_decisions`, whatever the batch around it looks like. The
 * positional list still goes out beside it, so an interrupt that mixes a keyed
 * order with an ordinary call is unambiguous on both readings.
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { Mock } from 'vitest';
import { act, waitFor } from '@testing-library/react';
import { renderHookWithProviders } from '@/test/utils';
import { settleMountEffect } from './chatHookHarness';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (k: string) => k }),
}));

vi.mock('@/lib/supabase', () => ({ supabase: null }));

vi.mock('../utils/threadStorage', () => ({
  getStoredThreadId: vi.fn().mockReturnValue(null),
  setStoredThreadId: vi.fn(),
  removeStoredThreadId: vi.fn(),
}));

vi.mock('../../utils/api', async () => (await import('./chatHookHarness')).apiMockModule());

import {
  getWorkflowStatus,
  replayThreadHistory,
  fetchThreadTurns,
  sendChatMessageStream,
  sendApprovalAnswer,
} from '../../utils/api';
import { useChatMessages } from '../useChatMessages';
import type { AssistantMessage } from '@/types/chat';

const mockStatus = getWorkflowStatus as Mock;
const mockReplay = replayThreadHistory as Mock;
const mockSend = sendChatMessageStream as Mock;
const mockAnswer = sendApprovalAnswer as Mock;
const mockTurns = fetchThreadTurns as Mock;

const INTERRUPT_ID = 'int-order-keyed';

const ORDER = { action: 'place', mode: 'live', vendor: 'moomoo', symbol: 'US.AAPL' };

/** One keyed order and one ordinary direct call, stopped together. */
const mixedInterrupt = {
  event: 'interrupt',
  interrupt_id: INTERRUPT_ID,
  kind: 'order_approval',
  action_requests: [
    {
      name: 'mcp__moomoo__trading_order_place',
      args: { code: 'US.AAPL', side: 'BUY', qty: '1' },
      tool_call_id: 'call-aapl',
      attempt_id: 'attempt-aapl',
      approval_id: 'appr-aapl',
      order: ORDER,
    },
    { name: 'mcp__moomoo__quote_stock_quote', args: { code: 'US.MSFT' }, approval_id: 'appr-msft' },
  ],
};

function cardsOf(messages: readonly unknown[]) {
  return messages
    .filter((m): m is AssistantMessage => (m as AssistantMessage).role === 'assistant')
    .flatMap((m) => Object.entries(m.toolApprovals || {}));
}

describe('useChatMessages: answering an interrupt that keyed an order', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockReplay.mockReset();
    mockReplay.mockResolvedValue(undefined);
    mockSend.mockReset();
    mockAnswer.mockReset();
    mockAnswer.mockResolvedValue({ disconnected: false, aborted: false });
    mockTurns.mockReset();
    mockTurns.mockResolvedValue({ turns: [], retry_checkpoint_id: null });
    mockStatus.mockReset();
    mockStatus.mockResolvedValue({ can_reconnect: false, status: 'completed' });
    mockSend.mockImplementation(async (...args: unknown[]) => {
      const onEvent = (args[3] as { onEvent: (e: Record<string, unknown>) => void }).onEvent;
      onEvent(mixedInterrupt);
      return { disconnected: false };
    });
  });

  // An order approval is answered like any other row: `POST
  // /approvals/{id}/answer` names the approval, which the server keys to the
  // attempt it raised for. The old batch body (`order_decisions` by attempt id)
  // is not sent at all.
  it('answers the keyed order by its own approval id, separately from the call beside it', async () => {
    const { result } = renderHookWithProviders(() => useChatMessages('ws-x', 'th-x'));
    await waitFor(() => expect(mockReplay).toHaveBeenCalled());
    await settleMountEffect();
    await act(async () => {
      await result.current.handleSendMessage('buy one AAPL and quote MSFT');
    });

    await waitFor(() => expect(cardsOf(result.current.messages)).toHaveLength(2));
    const [order, quote] = cardsOf(result.current.messages)
      .sort((a, b) => a[1].actionIndex - b[1].actionIndex);

    // The card is what carries the attempt to the click, which is the whole
    // chain this locks: interrupt to card to request.
    expect(order[1].attemptId).toBe('attempt-aapl');
    expect(order[1].order?.mode).toBe('live');
    expect(order[1].approvalId).toBe('appr-aapl');
    expect(quote[1].approvalId).toBe('appr-msft');

    await act(async () => {
      result.current.handleRejectToolCall(
        quote[1].approvalId!, INTERRUPT_ID,
        { index: quote[1].actionIndex, count: quote[1].actionCount },
        'not now', quote[1].attemptId,
      );
      await new Promise((r) => setTimeout(r, 0));
    });
    expect(mockAnswer).toHaveBeenCalledTimes(1);
    expect(mockAnswer.mock.calls[0].slice(0, 3)).toEqual(['appr-msft', 'deny', 'not now']);

    await act(async () => {
      result.current.handleApproveToolCall(
        order[1].approvalId!, INTERRUPT_ID,
        { index: order[1].actionIndex, count: order[1].actionCount },
        order[1].attemptId,
      );
      await new Promise((r) => setTimeout(r, 0));
    });

    await waitFor(() => expect(mockAnswer).toHaveBeenCalledTimes(2));
    expect(mockAnswer.mock.calls[1].slice(0, 2)).toEqual(['appr-aapl', 'approve']);
  });
});
