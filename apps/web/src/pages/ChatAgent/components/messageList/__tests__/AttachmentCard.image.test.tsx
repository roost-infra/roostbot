// @vitest-environment jsdom
/**
 * The user bubble's attachment card: a replayed screenshot carries only a
 * workspace path (no data URL), so the card must read it through the
 * authenticated workspace image component rather than a bare `<img src>`.
 */
import { afterEach, describe, it, expect } from 'vitest';
import '@/test/domEnv';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import React from 'react';
import { AttachmentCard } from '../attachments';

afterEach(cleanup);

describe('AttachmentCard image', () => {
  it('reads a replayed upload through its workspace path', () => {
    const { container } = render(
      <AttachmentCard
        attachment={{ name: 'chart.png', type: 'image/png', path: '.agents/uploads/019a.png' }}
      />,
    );
    const img = container.querySelector('img');
    expect(img).not.toBeNull();
    // Without a WorkspaceProvider (as here) the component falls back to the
    // raw path; with one it fetches the bytes with the Bearer header.
    expect(img?.getAttribute('src')).toBe('.agents/uploads/019a.png');
  });

  it('opens a live preview (data URL) full size on click', () => {
    render(
      <AttachmentCard
        attachment={{ name: 'chart.png', type: 'image/png', dataUrl: 'data:image/png;base64,AAAA' }}
      />,
    );
    expect(screen.getAllByRole('img')).toHaveLength(1);
    fireEvent.click(screen.getByRole('button'));
    expect(screen.getAllByRole('img')).toHaveLength(2);
  });

  it('keeps a non-image attachment on the file card', () => {
    render(<AttachmentCard attachment={{ name: 'notes.pdf', type: 'application/pdf', size: 2048 }} />);
    expect(screen.getByText('notes.pdf')).toBeInTheDocument();
    expect(screen.queryByRole('img')).toBeNull();
  });
});
