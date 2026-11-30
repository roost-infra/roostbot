// @vitest-environment node
/**
 * Refresh restore for task cards (issue #306): the live `subagent_*` frames are
 * transport-only, so a reload rebuilds every card from the subagent registry.
 * The assertions pin the two things that are easy to get wrong — the card key
 * (`task:<sa-id>`, the same fleet key live frames use, NOT the child thread id)
 * and the inactive/settled shape that keeps the replay from claiming liveness.
 */
import { describe, expect, it, vi } from 'vitest';
import type { AssistantMessage, ChatMessage } from '@/types/chat';
import type { ThreadSubagentRecord, ThreadSubagentsResponse } from '../../../utils/api';
import type { SubagentTerminalStatus } from '../subagentStatus';

vi.mock('../../../utils/api', () => ({
  getThreadSubagents: vi.fn(),
}));

import { rebuildSubagentCardsFromList, subagentCardFromRecord } from '../cardList';

const NOW = '2026-01-02T03:04:05Z';

function record(overrides: Partial<ThreadSubagentRecord> = {}): ThreadSubagentRecord {
  return {
    name: 'child-thread-uuid',
    thread_id: 'child-thread-uuid',
    parent_thread_id: 'parent-thread',
    title: '查 AAPL 估值',
    description: null,
    role: 'research',
    status: 'completed',
    created_at: NOW,
    summary: '查完了',
    ...overrides,
  };
}

function assistantWithChip(toolCallId = 'call-1'): ChatMessage {
  return {
    id: 'a1',
    role: 'assistant',
    content: '',
    contentSegments: [],
    reasoningProcesses: {},
    toolCallProcesses: {},
    subagentTasks: {
      [toolCallId]: {
        subagentId: toolCallId,
        description: '查 AAPL 估值',
        prompt: '查 AAPL 估值',
        type: 'research',
        action: 'init',
        status: 'running',
      },
    },
  } as unknown as AssistantMessage;
}

describe('subagentCardFromRecord', () => {
  it('keys the card by the registry task id, the id live frames use', () => {
    const entry = subagentCardFromRecord(record({ task_id: 'sa-1a2b3c4d' }));
    expect(entry).toMatchObject({
      agentId: 'task:sa-1a2b3c4d',
      patch: {
        agentId: 'task:sa-1a2b3c4d',
        taskId: 'task:sa-1a2b3c4d',
        displayId: 'Task-sa-1a2b3c4d',
        description: '查 AAPL 估值',
        prompt: '查 AAPL 估值',
        type: 'research',
        status: 'completed',
        isActive: false,
      },
    });
    // A settled row is terminal truth: it may settle even a card a live frame
    // re-activated first, so it is not held back as "history".
    expect(entry?.patch.isHistory).toBeUndefined();
  });

  it('falls back to the row name when the server predates task_id', () => {
    // Legacy route rows name the child thread; the task routes accept that id
    // too, so the card is still openable — it just cannot merge with live keys.
    const entry = subagentCardFromRecord(record());
    expect(entry?.agentId).toBe('task:child-thread-uuid');
  });

  it('ages a settled card from created_at, the only time the row carries', () => {
    const entry = subagentCardFromRecord(record({ task_id: 'sa-1a2b3c4d' }));
    expect(entry?.patch.lastActivityMs).toBe(Date.parse(NOW));
  });

  it('does not age or settle a running card', () => {
    const entry = subagentCardFromRecord(record({ task_id: 'sa-1a2b3c4d', status: 'running' }));
    expect(entry?.patch.status).toBe('active');
    expect(entry?.patch.lastActivityMs).toBeUndefined();
    expect(entry?.patch.isActive).toBe(false);
  });

  it('invents no status for a legacy row with no registry entry', () => {
    const entry = subagentCardFromRecord(record({ task_id: 'sa-1a2b3c4d', status: null, role: null }));
    expect(entry?.patch.status).toBeUndefined();
    expect(entry?.patch.type).toBe('general-purpose');
  });

  it('returns null for a row that names no id at all', () => {
    expect(subagentCardFromRecord(record({ name: '', task_id: '' }))).toBeNull();
  });
});

describe('rebuildSubagentCardsFromList', () => {
  it('creates one inactive card per child thread the thread spawned', async () => {
    const updateSubagentCard = vi.fn();
    const terminalOutcomes = new Map<string, SubagentTerminalStatus>();

    const applied = await rebuildSubagentCardsFromList({
      threadId: 'parent-thread',
      updateSubagentCard,
      terminalOutcomes,
      load: async () => ({
        subagents: [
          record({ task_id: 'sa-11111111' }),
          record({ task_id: 'sa-22222222', status: 'failed', title: '第二件事' }),
          record({ task_id: 'sa-33333333', status: 'running', title: '还在跑' }),
        ],
      }),
    });

    expect(applied).toBe(3);
    expect(updateSubagentCard).toHaveBeenCalledTimes(3);
    expect(updateSubagentCard).toHaveBeenNthCalledWith(1, 'task:sa-11111111', expect.objectContaining({
      status: 'completed', isActive: false,
    }));
    // Wire spelling is normalized for the display vocabulary.
    expect(updateSubagentCard).toHaveBeenNthCalledWith(2, 'task:sa-22222222', expect.objectContaining({ status: 'error' }));
    // A still-running child is replayed as history so it cannot overwrite a live card.
    expect(updateSubagentCard).toHaveBeenNthCalledWith(3, 'task:sa-33333333', expect.objectContaining({ status: 'active', isHistory: true }));
  });

  it('does not reopen a task this view already saw settle', async () => {
    const updateSubagentCard = vi.fn();
    const terminalOutcomes = new Map([['sa-11111111', 'completed' as const]]);

    const applied = await rebuildSubagentCardsFromList({
      threadId: 'parent-thread',
      updateSubagentCard,
      terminalOutcomes,
      load: async () => ({ subagents: [record({ task_id: 'sa-11111111', status: 'running' })] }),
    });

    expect(applied).toBe(0);
    expect(updateSubagentCard).not.toHaveBeenCalled();
  });

  it('stamps a replayed inline card row with the registry terminal status', async () => {
    let messages: ChatMessage[] = [assistantWithChip()];
    const setMessages = (update: (prev: ChatMessage[]) => ChatMessage[]) => {
      messages = update(messages);
    };
    const toolCalls = new Map([['call-1', 'task:sa-1a2b3c4d']]);

    await rebuildSubagentCardsFromList({
      threadId: 'parent-thread',
      updateSubagentCard: vi.fn(),
      setMessages,
      toolCalls,
      load: async () => ({ subagents: [record({ task_id: 'sa-1a2b3c4d' })] }),
    });

    expect((messages[0] as AssistantMessage).subagentTasks?.['call-1'].status).toBe('completed');
  });

  it('skips a row whose settle was retracted while the snapshot was in flight', async () => {
    // The read went out while the task was settled; a resume landed meanwhile and
    // retracted that outcome (the tool-call handler deletes it before bumping the
    // run). The response still says "completed" — applying it would re-record the
    // old terminal and settle the card over the run that just began.
    const updateSubagentCard = vi.fn();
    const setMessages = vi.fn();
    const toolCalls = new Map([['call-1', 'task:sa-1a2b3c4d']]);
    const terminalOutcomes = new Map<string, SubagentTerminalStatus>([['sa-1a2b3c4d', 'completed']]);

    let resolveLoad!: (value: ThreadSubagentsResponse) => void;
    const pending = rebuildSubagentCardsFromList({
      threadId: 'parent-thread',
      updateSubagentCard,
      terminalOutcomes,
      setMessages,
      toolCalls,
      load: () => new Promise<ThreadSubagentsResponse>((resolve) => { resolveLoad = resolve; }),
    });

    terminalOutcomes.delete('sa-1a2b3c4d');
    resolveLoad({ subagents: [record({ task_id: 'sa-1a2b3c4d', status: 'completed' })] });

    expect(await pending).toBe(0);
    expect(updateSubagentCard).not.toHaveBeenCalled();
    expect(setMessages).not.toHaveBeenCalled();
    expect(terminalOutcomes.has('sa-1a2b3c4d')).toBe(false);
  });

  it('still applies a terminal row whose settle stands', async () => {
    const updateSubagentCard = vi.fn();
    const terminalOutcomes = new Map<string, SubagentTerminalStatus>([['sa-1a2b3c4d', 'completed']]);

    const applied = await rebuildSubagentCardsFromList({
      threadId: 'parent-thread',
      updateSubagentCard,
      terminalOutcomes,
      load: async () => ({ subagents: [record({ task_id: 'sa-1a2b3c4d', status: 'completed' })] }),
    });

    expect(applied).toBe(1);
    expect(updateSubagentCard).toHaveBeenCalledWith('task:sa-1a2b3c4d', expect.objectContaining({
      status: 'completed', isActive: false,
    }));
    expect(terminalOutcomes.get('sa-1a2b3c4d')).toBe('completed');
  });

  it('keeps the transcript load alive when the registry read fails', async () => {
    const updateSubagentCard = vi.fn();
    const applied = await rebuildSubagentCardsFromList({
      threadId: 'parent-thread',
      updateSubagentCard,
      load: async () => { throw new Error('503'); },
    });
    expect(applied).toBe(0);
    expect(updateSubagentCard).not.toHaveBeenCalled();
  });

  it('does nothing for a cancelled load or a default thread', async () => {
    const updateSubagentCard = vi.fn();
    const load = vi.fn();
    expect(await rebuildSubagentCardsFromList({
      threadId: 'parent-thread', updateSubagentCard, load, isCancelled: () => true,
    })).toBe(0);
    expect(load).not.toHaveBeenCalled();

    expect(await rebuildSubagentCardsFromList({
      threadId: '__default__', updateSubagentCard, load,
    })).toBe(0);
    expect(load).not.toHaveBeenCalled();
  });
});
