/**
 * Deterministic turn for the streaming smoothness benchmark: the reply text
 * (built in ./replyFixture.js) as SSE events, plus the reasoning and tool-call
 * traffic around it.
 */

import { sseEvents } from '../helpers/mockResponses.js';
import { END_MARKER, buildReply } from './replyFixture.js';

export { END_MARKER, buildReply };

/** The call whose tab the `tool` panel scenario keeps open, and the output its record is replaced with. */
export const TAB_CALL = 'toolu_p4';
export const TAB_CALL_OUTPUT = 'replaced-call-output';

/**
 * The whole turn as SSE events: reasoning, four tool calls, then the reply,
 * every text event split to `chunkChars` so the stream arrives at token cadence.
 *
 * `toolTabPause` is for a run with a call's tab open beside the reply: the
 * stream waits that many ms before the reply, long enough to open the tab,
 * and after the reply the call's result arrives again with new output, which
 * replaces its record the way a running call's result does.
 */
export function buildEvents(chunkChars = 8, { toolTabPause = 0, sections = 6 } = {}) {
  const events = [];
  events.push(sseEvents.messageChunk('start', 'reasoning_signal'));
  for (const c of chunk(buildReasoning(), chunkChars)) events.push(sseEvents.messageChunk(c, 'reasoning'));
  events.push(sseEvents.messageChunk('complete', 'reasoning_signal'));
  const calls = ['toolu_p1', 'toolu_p2', 'toolu_p3', TAB_CALL];
  events.push(sseEvents.toolCalls(calls.map((id, i) => ({ name: 'bash', args: { command: `echo ${i}` }, id }))));
  events.push(sseEvents.finishToolCalls());
  for (const id of calls) events.push({ ...sseEvents.toolCallResult(id, 'ok'), delayAfter: 150 });
  if (toolTabPause) events[events.length - 1].delayAfter = toolTabPause;
  for (const c of chunk(buildReply(sections), chunkChars)) events.push(sseEvents.messageChunk(c));
  if (toolTabPause) events.push(sseEvents.toolCallResult(TAB_CALL, TAB_CALL_OUTPUT));
  events.push(sseEvents.finishStop());
  events.push(sseEvents.creditUsage());
  return events;
}

/** A Python module of `lines` lines: the file the panel scenario keeps open. */
export function buildCodeFile(lines = 300) {
  const out = ['"""Signal research helpers."""', 'import numpy as np', 'import pandas as pd', ''];
  for (let i = 0; out.length < lines; i++) {
    const window = 10 + (i % 20);
    const clip = 2 + (i % 3);
    out.push(
      '',
      `def signal_${i}(prices: pd.DataFrame, window: int = ${window}) -> pd.Series:`,
      `    """Rolling z-score of the close over ${window} sessions, clipped at ${clip}."""`,
      '    close = prices["close"].astype(float)',
      '    mean = close.rolling(window).mean()',
      '    std = close.rolling(window).std(ddof=0)',
      `    return ((close - mean) / std).clip(-${clip}, ${clip}).fillna(0.0)`,
    );
  }
  return out.slice(0, lines).join('\n');
}

/** A reasoning block with enough prose to fill a live row several times over. */
export function buildReasoning() {
  return [
    '**Framing the question**',
    'The user wants an earnings deep dive. I should cover growth, margins, cash generation, the main risks and valuation, and close with a positioning summary.',
    'I will pull the last eight quarters from the filings tool, compute margin trends, and cross-check the guidance commentary from the call transcript before writing.',
    'Structure: six sections, each with a short thesis list, a code sample where a reader may want to reproduce the number, and one table for the quarterly view.',
  ].join('\n\n');
}

/** Split text into token-sized chunks (about `size` chars, never inside a surrogate pair). */
export function chunk(text, size = 8) {
  // A zero or negative size never advances the loop; fail loudly rather than
  // let PERF_CHUNK_CHARS=0 hang the benchmark until its timeout.
  if (!Number.isSafeInteger(size) || size < 1) {
    throw new RangeError(`chunk size must be a positive integer, got ${size}`);
  }
  const out = [];
  let i = 0;
  while (i < text.length) {
    let end = Math.min(text.length, i + size);
    if (end < text.length && /[\uD800-\uDBFF]/.test(text[end - 1])) end += 1;
    out.push(text.slice(i, end));
    i = end;
  }
  return out;
}
