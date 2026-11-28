// @vitest-environment jsdom
/**
 * A user turn that is only screenshots: the bubble must still draw, with its
 * attachment cards under it, and a click on one must open it full size.
 *
 * History replay restores `metadata.attachments` onto the row (see
 * `historyHandlers`); this pins what the transcript does with them once the
 * row has no words of its own.
 */
import React from 'react';
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render } from '@testing-library/react';

import '@/test/domEnv';
import i18n, { initI18n } from '@/i18n';
import enUS from '@/locales/en-US.json';
import { MessageBubble } from '../MessageBubble';
import { MessageActionsProvider } from '../MessageActionsContext';
import type { MessageRecord } from '../types';

vi.mock('@/hooks/useUser', () => ({
  useUser: () => ({ user: null }),
}));

vi.mock('@/contexts/ThemeContext', () => ({
  useTheme: () => ({ theme: 'dark' }),
}));

beforeAll(async () => {
  await initI18n({ 'en-US': { translation: enUS } });
  await i18n.changeLanguage('en-US');
});

afterEach(cleanup);

const IMAGE = {
  name: 'GOOGL 1D',
  type: 'image/png',
  path: '.agents/uploads/019a-image.png',
  url: '/api/v1/workspaces/ws-1/files/download?path=.agents/uploads/019a-image.png',
};

function renderBubble(message: MessageRecord) {
  return render(
    <MessageActionsProvider actions={{}}>
      <MessageBubble message={message} turnIndex={0} isTurnTail={false} readOnly />
    </MessageActionsProvider>,
  );
}

function imageOnly(attachments: Array<Record<string, unknown>>): MessageRecord {
  return {
    id: 'm-image',
    role: 'user',
    content: '',
    contentType: 'text',
    timestamp: new Date('2026-08-01T00:00:00Z'),
    isStreaming: false,
    isHistory: true,
    attachments,
  } as MessageRecord;
}

describe('MessageBubble — image-only user turn', () => {
  it('draws the bubble and its single screenshot', () => {
    const { container } = renderBubble(imageOnly([IMAGE]));

    expect(container.querySelector('[data-message-role="user"]')).not.toBeNull();
    const img = container.querySelector('img');
    expect(img).not.toBeNull();
    // No workspace context here, so the card falls back to the raw path.
    expect(img?.getAttribute('src')).toBe(IMAGE.path);
  });

  it('draws every screenshot of a multi-image turn', () => {
    const second = { ...IMAGE, name: 'NVDA', path: '.agents/uploads/019a-image-2.png' };
    const { container } = renderBubble(imageOnly([IMAGE, second]));

    expect(container.querySelectorAll('img')).toHaveLength(2);
  });

  it('opens a screenshot full size on click', () => {
    const { container } = renderBubble(imageOnly([IMAGE]));
    const img = container.querySelector('img')!;

    fireEvent.click(img);
    // The lightbox portals to <body>: the card's image and the full-size copy.
    expect(document.body.querySelectorAll('img')).toHaveLength(2);
  });
});
