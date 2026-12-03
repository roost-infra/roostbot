/**
 * Copy helpers for the Rooms page.
 *
 * Kept out of the page components so the list and the panel agree on what a
 * responder setting is called, and so the locale-key sweep has one place to
 * find every variant.
 */

/** The catalog key naming a responder value ("everyone", "mentions", one bot). */
export function responderLabelKey(responder: string | null | undefined): string {
  // The Rust room view answers `responder: null` (v1 has no responder column).
  // An older frontend assumed the field always came back as a string, so a
  // null crashed the whole Rooms panel with `startsWith of null`.
  if (!responder) return 'rooms.responder.everyone';
  if (responder.startsWith('member:')) return 'rooms.responder.single';
  return responder === 'mentions' ? 'rooms.responder.mentions' : 'rooms.responder.everyone';
}
