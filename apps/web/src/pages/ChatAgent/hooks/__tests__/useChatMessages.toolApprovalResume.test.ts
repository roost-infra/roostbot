/**
 * A refused resume must hand the tool-approval card back.
 *
 * The click settles the card the moment it is made, because that is the only
 * optimistic state the user gets. Admission can still refuse the resume (429
 * or 503), and then no run opened and the backend is still holding the stopped
 * call, so a card left reading "Approved" with its controls gone is a dead
 * end: nothing on screen can answer the interrupt, and nothing says the
 * decision never went out.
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

const INTERRUPT_ID = 'int-order-1';

const toolInterrupt = {
  event: 'interrupt',
  interrupt_id: INTERRUPT_ID,
  action_requests: [
    {
      name: 'mcp__moomoo__trading_order_place',
      args: { acc_id: '12345678', code: 'US.AAPL', side: 'BUY', qty: '1', price: '100' },
    },
  ],
};

const BATCH_ID = 'int-order-batch';

/** Two stopped calls under one interrupt, which the resume must answer together. */
const batchedInterrupt = {
  event: 'interrupt',
  interrupt_id: BATCH_ID,
  action_requests: [
    { name: 'mcp__moomoo__trading_order_place', args: { code: 'US.AAPL', side: 'BUY', qty: '1' } },
    { name: 'mcp__moomoo__trading_order_place', args: { code: 'US.MSFT', side: 'SELL', qty: '2' } },
  ],
};

/** The card for the stopped call, wherever it landed. */
function approvalCard(messages: readonly unknown[]) {
  return messages
    .filter((m): m is AssistantMessage => (m as AssistantMessage).role === 'assistant')
    .map((m) => m.toolApprovals?.[INTERRUPT_ID])
    .find(Boolean);
}

describe('useChatMessages: a refused resume of a tool approval', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockReplay.mockReset();
    mockReplay.mockResolvedValue(undefined);
    mockSend.mockReset();
    mockAnswer.mockReset();
    mockTurns.mockReset();
    mockTurns.mockResolvedValue({ turns: [], retry_checkpoint_id: null });
    mockStatus.mockReset();
    mockStatus.mockResolvedValue({ can_reconnect: false, status: 'completed' });
    mockSend.mockImplementation(async (...args: unknown[]) => {
      const onEvent = (args[3] as { onEvent: (e: Record<string, unknown>) => void }).onEvent;
      onEvent(toolInterrupt);
      return { disconnected: false };
    });
  });

  async function raiseApproval() {
    const { result } = renderHookWithProviders(() => useChatMessages('ws-x', 'th-x'));
    await waitFor(() => expect(mockReplay).toHaveBeenCalled());
    await settleMountEffect();
    await act(async () => {
      await result.current.handleSendMessage('buy one AAPL');
    });
    await waitFor(() => expect(approvalCard(result.current.messages)?.status).toBe('pending'));
    return result;
  }

  const clickApprove = async (result: Awaited<ReturnType<typeof raiseApproval>>) => {
    await act(async () => {
      result.current.handleApproveToolCall(INTERRUPT_ID, INTERRUPT_ID, { index: 0, count: 1 });
      await new Promise((r) => setTimeout(r, 0));
    });
  };

  it('puts the card back to pending so the stopped call can still be answered', async () => {
    const result = await raiseApproval();
    mockAnswer.mockRejectedValue({ status: 429, rateLimitInfo: { message: 'Out of credits' } });

    await clickApprove(result);
    await waitFor(() => expect(mockAnswer).toHaveBeenCalledTimes(1));
    await settleMountEffect();

    expect(approvalCard(result.current.messages)?.status).toBe('pending');
    // The row is the approval id; the whole set is one call on our route.
    expect(mockAnswer.mock.calls[0].slice(0, 2)).toEqual([INTERRUPT_ID, 'approve']);
  });

  it('accepts the retried decision instead of half-filling the batch', async () => {
    const result = await raiseApproval();
    mockAnswer.mockRejectedValueOnce({ status: 503, errorInfo: { message: 'Service unavailable' } });
    mockAnswer.mockResolvedValue({ disconnected: false, aborted: false });

    await clickApprove(result);
    await waitFor(() => expect(mockAnswer).toHaveBeenCalledTimes(1));
    await settleMountEffect();

    // The retry has to reach the wire as a fresh answer: a card settled by the
    // refused attempt would offer nothing to click, and a stale slot would keep
    // the row from being answered at all.
    expect(approvalCard(result.current.messages)?.status).toBe('pending');
    await clickApprove(result);
    await waitFor(() => expect(mockAnswer).toHaveBeenCalledTimes(2));
    expect(mockAnswer.mock.calls[1].slice(0, 2)).toEqual([INTERRUPT_ID, 'approve']);
  });

  it('leaves no continuation bubble when admission refuses the answer', async () => {
    const result = await raiseApproval();
    mockAnswer.mockRejectedValueOnce({
      status: 409,
      errorInfo: { code: 'turn_in_progress', message: 'a turn is still running' },
    });
    const before = result.current.messages.filter((m) => m.role === 'assistant' && m.id.startsWith('assistant-hitl-'));

    await clickApprove(result);
    await waitFor(() => expect(mockAnswer).toHaveBeenCalledTimes(1));
    await settleMountEffect();

    // A refusal before the 202 opens no run, so the transcript grows none.
    expect(result.current.messages.filter((m) => m.role === 'assistant' && m.id.startsWith('assistant-hitl-'))).toHaveLength(before.length);
    // The row is untouched and can be answered again.
    expect(approvalCard(result.current.messages)).toMatchObject({ status: 'pending' });
  });
});

describe('useChatMessages: an interrupt that stopped two calls', () => {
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
      onEvent(batchedInterrupt);
      return { disconnected: false };
    });
  });

  // The route answers one approval row per request, so each click goes out on
  // its own: a batch that waited for every card would leave a settled card
  // unanswerable if the other was never clicked.
  it('answers each card on its own, in the order they were clicked', async () => {
    const { result } = renderHookWithProviders(() => useChatMessages('ws-x', 'th-x'));
    await waitFor(() => expect(mockReplay).toHaveBeenCalled());
    await settleMountEffect();
    await act(async () => {
      await result.current.handleSendMessage('place both orders');
    });

    const cards = () => result.current.messages
      .filter((m): m is AssistantMessage => (m as AssistantMessage).role === 'assistant')
      .flatMap((m) => Object.entries(m.toolApprovals || {}));
    await waitFor(() => expect(cards()).toHaveLength(2));
    const [first, second] = cards().sort((a, b) => a[1].actionIndex - b[1].actionIndex);

    await act(async () => {
      result.current.handleRejectToolCall(
        second[0], BATCH_ID, { index: second[1].actionIndex, count: second[1].actionCount }, 'not this one',
      );
      await new Promise((r) => setTimeout(r, 0));
    });
    expect(mockAnswer).toHaveBeenCalledTimes(1);
    expect(mockAnswer.mock.calls[0].slice(0, 3)).toEqual([second[0], 'deny', 'not this one']);

    await act(async () => {
      result.current.handleApproveToolCall(
        first[0], BATCH_ID, { index: first[1].actionIndex, count: first[1].actionCount },
      );
      await new Promise((r) => setTimeout(r, 0));
    });
    await waitFor(() => expect(mockAnswer).toHaveBeenCalledTimes(2));
    expect(mockAnswer.mock.calls[1].slice(0, 2)).toEqual([first[0], 'approve']);
  });
});
