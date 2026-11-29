// @vitest-environment jsdom
/**
 * A one-symbol quote card is a door to that symbol's live chart (issue #114).
 *
 * The artifact here deliberately carries no top-level `symbol`: a message
 * stored before the backend stamped it (and an older backend) still names the
 * stock in its one row, and the real MessageList surface must read it and call
 * onOpenChart, not the tool-detail fallback.
 */
import React from 'react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';

import '@/test/domEnv';
import { renderWithProviders } from '@/test/utils';
import { MessageContentSegments } from '../MessageList';
import { MessageActionsProvider } from '../messageList/MessageActionsContext';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));

vi.mock('../Markdown', () => ({
  default: ({ content }: { content: string }) => <div>{content}</div>,
  CodeBlock: ({ children }: { children?: React.ReactNode }) => <pre>{children}</pre>,
}));

vi.mock('@/hooks/useMcpServers', async (importActual) => ({
  ...(await importActual<typeof import('@/hooks/useMcpServers')>()),
  useBrokerages: () => ({ data: [] }),
}));

const QUOTE_ID = 'call-quote';

const QUOTE_ARTIFACT = {
  type: 'quote',
  as_of: '2026-11-28T02:30:00.000Z',
  // No top-level `symbol`: the row is the only place the symbol is named.
  quotes: [{
    symbol: '600519.SH',
    name: '贵州茅台',
    price: 1472.36,
    change: 4.0,
    change_percent: 0.23,
    previous_close: 1468.36,
    currency: 'CNY',
    asset_class: 'equity',
  }],
};

function proc(toolName: string, toolCallId: string, artifact: Record<string, unknown>) {
  return {
    toolName,
    toolCallId,
    toolCall: { name: toolName, args: {} },
    toolCallResult: { content: '', tool_call_id: toolCallId, artifact },
    isInProgress: false,
    isComplete: true,
    isFailed: false,
    order: 0,
  };
}

afterEach(cleanup);

describe('clicking a one-symbol quote card', () => {
  it('opens the symbol’s chart instead of the tool detail', () => {
    const onOpenChart = vi.fn();
    const onToolCallDetailClick = vi.fn();
    renderWithProviders(
      <MessageActionsProvider actions={{ onOpenChart, onToolCallDetailClick }}>
        <MessageContentSegments
          segments={[{ type: 'tool_call', toolCallId: QUOTE_ID }] as never}
          reasoningProcesses={{}}
          toolCallProcesses={{ [QUOTE_ID]: proc('get_quote', QUOTE_ID, QUOTE_ARTIFACT) } as never}
          todoListProcesses={{}}
          subagentTasks={{}}
          isStreaming={false}
        />
      </MessageActionsProvider>,
    );

    fireEvent.click(screen.getByText('600519.SH'));

    expect(onOpenChart).toHaveBeenCalledWith({ symbol: '600519.SH' });
    expect(onToolCallDetailClick).not.toHaveBeenCalled();
  });

  it('keeps a multi-symbol quote on the tool detail', () => {
    const onOpenChart = vi.fn();
    const onToolCallDetailClick = vi.fn();
    renderWithProviders(
      <MessageActionsProvider actions={{ onOpenChart, onToolCallDetailClick }}>
        <MessageContentSegments
          segments={[{ type: 'tool_call', toolCallId: QUOTE_ID }] as never}
          reasoningProcesses={{}}
          toolCallProcesses={{
            [QUOTE_ID]: proc('get_quote', QUOTE_ID, {
              type: 'quote',
              quotes: [
                { symbol: 'AAPL', name: 'Apple', price: 245.1, change_percent: 0.49, currency: 'USD' },
                { symbol: 'MSFT', name: 'Microsoft', price: 410.2, change_percent: 0.31, currency: 'USD' },
              ],
            }),
          } as never}
          todoListProcesses={{}}
          subagentTasks={{}}
          isStreaming={false}
        />
      </MessageActionsProvider>,
    );

    fireEvent.click(screen.getByText('AAPL').closest('tr') ?? screen.getByText('AAPL'));

    expect(onOpenChart).not.toHaveBeenCalled();
    expect(onToolCallDetailClick).toHaveBeenCalledTimes(1);
  });
});
