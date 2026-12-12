/**
 * Live frames the conversation's event stream already parses.
 *
 * `streamFetch` publishes each roostbot notification here. The trajectory
 * view reads the reduced items; it does not open a second stream.
 */
import type { RoostbotFrameWithEvent } from '@/lib/roostbot/frames';
import { applyFrame, emptySource, isTrajectoryFrame, type TrajectorySource } from './source';

const sources = new Map<string, TrajectorySource>();
const listeners = new Set<(threadId: string) => void>();
const EMPTY = emptySource();

export function publishTrajectoryFrame(payload: unknown): void {
  if (!isTrajectoryFrame(payload)) return;
  const frame = payload as RoostbotFrameWithEvent;
  const threadId = frame.thread_id;
  const prev = sources.get(threadId) ?? EMPTY;
  const next = applyFrame(prev, frame);
  if (next === prev) return;
  sources.set(threadId, next);
  for (const listener of [...listeners]) listener(threadId);
}

export function readLiveSource(threadId: string): TrajectorySource {
  return sources.get(threadId) ?? EMPTY;
}

export function subscribeLiveSource(listener: (threadId: string) => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/** Test isolation. The conversation stream is process-wide. */
export function resetTrajectoryLiveForTests(): void {
  sources.clear();
  listeners.clear();
}
