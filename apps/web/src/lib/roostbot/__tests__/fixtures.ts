/**
 * Fixtures shaped like **our** wire (`crates/roostbot-protocol`), not like
 * dsalpha's events: a test that fed hand-made frontend events would prove
 * nothing about the adapter under test.
 */
import type { RoostbotFrameWithEvent, RoostbotItem } from '../frames';

export const RUN_ID = '11111111-1111-7111-8111-111111111111';
export const THREAD_ID = '22222222-2222-7222-8222-222222222222';

/** A frame as `streamFetch` hands it to `onEvent`: `data` + `event` + `_eventId`. */
export function frame(
  seq: number,
  type: string,
  payload: Record<string, unknown> = {},
): RoostbotFrameWithEvent {
  return {
    run_id: RUN_ID,
    thread_id: THREAD_ID,
    seq,
    type,
    // The parser sets `event` from the SSE `event:` line, which our encoder
    // fills with `Notification::type_name` — the same string as `type`.
    event: type,
    // `id: run:<run_id>#<seq>` does not parseInt, so the parser keeps the string.
    _eventId: `run:${RUN_ID}#${seq}`,
    ...payload,
  };
}

/** An item with its kind payload flattened (`#[serde(flatten)]`), as on the wire. */
export function item(
  type: string,
  fields: Record<string, unknown> = {},
  base: Partial<RoostbotItem> = {},
): RoostbotItem {
  return {
    id: 'item-1',
    turn_id: 'turn-1',
    status: 'completed',
    type,
    ...fields,
    ...base,
  };
}

/** The same item as storage returns it: it carries the thread's `seq`. */
export function storedItem(
  seq: number,
  type: string,
  fields: Record<string, unknown> = {},
  base: Partial<RoostbotItem> = {},
): RoostbotItem {
  return { ...item(type, fields, base), seq };
}
