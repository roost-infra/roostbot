import { describe, expect, it } from 'vitest';
import { responderLabelKey } from '../roomsCopy';

describe('responderLabelKey', () => {
  it('treats the Rust room view null responder as everyone', () => {
    expect(responderLabelKey(null)).toBe('rooms.responder.everyone');
    expect(responderLabelKey(undefined)).toBe('rooms.responder.everyone');
  });

  it('keeps the explicit responder spellings', () => {
    expect(responderLabelKey('mentions')).toBe('rooms.responder.mentions');
    expect(responderLabelKey('member:bot-2')).toBe('rooms.responder.single');
  });
});
