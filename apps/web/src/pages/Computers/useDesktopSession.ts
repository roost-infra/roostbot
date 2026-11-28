import { useEffect, useRef, useState } from 'react';
import { useQueryClient } from '@tanstack/react-query';

import { apiErrorObject, apiErrorStatus, formatApiErrorDetail } from '@/api/errors';
import { waitForOnline } from '@/lib/network';
import { invalidateMachine } from '@/pages/ChatAgent/hooks/useComputers';

import {
  desktopProtocols,
  desktopSocketAddress,
  getDesktopPreview,
  releaseDesktop,
  requestDesktop,
  type DesktopRole,
} from './desktopApi';
import { keyboardFrameForEvent, mapPointerToFrame, mouseFrame, pasteFrame, type FrameSize } from './desktopInput';

type SessionState =
  | { status: 'idle' }
  | { status: 'connecting' | 'connected' | 'reconnecting'; role: DesktopRole; fallback?: boolean }
  | { status: 'closed' | 'revoked' }
  | { status: 'busy'; role: DesktopRole }
  | { status: 'error'; message?: string };

interface Attempt {
  release?: () => Promise<void>;
  disconnect?: () => void;
  stopWatching?: () => void;
  socket?: WebSocket;
}

const RETRIES = 3;
const STABLE_AFTER_MS = 30_000;
const REST_POLL_MS = 5_000;
const POINTER_MOVE_MS = 33; // ~30fps，服务端还有 30 条/秒的硬限流

/** 服务端 `ready` / `frame` / `error` 帧的最小形状。 */
type ServerFrame =
  | { type: 'ready'; role: DesktopRole; session_id: string; fps?: number }
  | { type: 'frame'; png_b64: string; ts: string; width: number; height: number }
  | { type: 'ping'; ts: string }
  | { type: 'pong'; ts: string }
  | { type: 'error'; code: string; message?: string };

function releaseQuietly(release: Attempt['release']): Promise<void> | undefined {
  return release?.().catch(() => {});
}

function parseServerFrame(raw: unknown): ServerFrame | null {
  if (typeof raw !== 'string') return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!parsed || typeof parsed !== 'object') return null;
    const type = (parsed as { type?: unknown }).type;
    if (type === 'ready' || type === 'frame' || type === 'ping' || type === 'pong' || type === 'error') {
      return parsed as ServerFrame;
    }
    return null;
  } catch {
    return null;
  }
}

export function useDesktopSession(computerId: string) {
  const [state, setState] = useState<SessionState>({ status: 'idle' });
  const vnc = useRef<HTMLDivElement>(null);
  const picture = useRef<HTMLImageElement>(null);
  const active = useRef<Attempt | null>(null);
  const frameSize = useRef<FrameSize | null>(null);
  const queryClient = useQueryClient();

  function dispose() {
    const attempt = active.current;
    active.current = null;
    attempt?.stopWatching?.();
    attempt?.disconnect?.();
    void releaseQuietly(attempt?.release);
    frameSize.current = null;
  }

  useEffect(() => dispose, []);

  /** WS 连不上时退回 REST 截图轮询（只读；输入只走 WS）。 */
  function startRestFallback(
    attempt: Attempt,
    onConnected: (fallback: boolean) => void,
    onFatal: (error: unknown) => void,
  ) {
    let objectUrl: string | null = null;
    let cancelled = false;
    let timer: number | undefined;
    const controller = new AbortController();

    async function tick() {
      if (cancelled || active.current !== attempt) return;
      try {
        const blob = await getDesktopPreview(computerId, controller.signal);
        if (cancelled || active.current !== attempt) return;
        if (objectUrl) URL.revokeObjectURL(objectUrl);
        objectUrl = URL.createObjectURL(blob);
        if (picture.current) picture.current.src = objectUrl;
        onConnected(true);
      } catch (error) {
        if (cancelled || active.current !== attempt) return;
        if (controller.signal.aborted) return;
        // 一次轮询失败不结束会话：前端已有重连/退避逻辑，下一拍再试。
        if (apiErrorStatus(error) === 404 || apiErrorStatus(error) === 403) {
          onFatal(error);
        }
      }
    }

    attempt.disconnect = () => {
      cancelled = true;
      controller.abort();
      if (timer !== undefined) window.clearInterval(timer);
      if (objectUrl) URL.revokeObjectURL(objectUrl);
    };
    void tick();
    timer = window.setInterval(() => { void tick(); }, REST_POLL_MS);
  }

  async function start(role: DesktopRole, takeover: boolean, retriesLeft?: number) {
    if (active.current) return;
    const attempt: Attempt = {};
    active.current = attempt;
    setState({ status: retriesLeft === undefined ? 'connecting' : 'reconnecting', role });
    let connectedAt: number | undefined;
    let stopInput: (() => void) | undefined;

    function finish(next: SessionState) {
      if (active.current !== attempt) return;
      dispose();
      setState(next);
    }

    function send(frame: unknown) {
      if (active.current !== attempt) return false;
      const socket = attempt.socket;
      if (!socket || socket.readyState !== WebSocket.OPEN) return false;
      socket.send(JSON.stringify(frame));
      return true;
    }

    function connected(fallback = false) {
      if (active.current !== attempt || connectedAt !== undefined) return;
      connectedAt = performance.now();
      const offline = () => { void recover(); };
      window.addEventListener('offline', offline);
      attempt.stopWatching = () => window.removeEventListener('offline', offline);
      setState({ status: 'connected', role, fallback });
      if (role === 'control' && !fallback) stopInput = attachInput(send);
    }

    function attachInput(sendFrame: (frame: unknown) => boolean): () => void {
      const surface = vnc.current;
      if (!surface) return () => {};
      let lastMove = 0;
      let pressed = false;

      const pointOf = (event: PointerEvent | MouseEvent) => {
        const rect = surface.getBoundingClientRect();
        if (!frameSize.current) return null;
        return mapPointerToFrame(event.clientX, event.clientY, rect, frameSize.current);
      };

      const onPointerMove = (event: PointerEvent) => {
        const now = performance.now();
        if (now - lastMove < POINTER_MOVE_MS) return;
        lastMove = now;
        const point = pointOf(event);
        if (point) sendFrame(mouseFrame('move', point));
      };
      const onPointerDown = (event: PointerEvent) => {
        if (event.button > 2) return;
        const point = pointOf(event);
        if (!point) return;
        pressed = true;
        surface.setPointerCapture?.(event.pointerId);
        const button = event.button === 2 ? 'right' : event.button === 1 ? 'middle' : 'left';
        sendFrame(mouseFrame('down', point, button));
      };
      const onPointerUp = (event: PointerEvent) => {
        if (!pressed) return;
        pressed = false;
        const point = pointOf(event);
        if (!point) return;
        const button = event.button === 2 ? 'right' : event.button === 1 ? 'middle' : 'left';
        sendFrame(mouseFrame('up', point, button));
      };
      const onKeyDown = (event: KeyboardEvent) => {
        const frame = keyboardFrameForEvent(event);
        if (!frame) return;
        // 方向键 / 空格会把页面滚走；桌面输入要吃掉默认行为。
        if ([' ', 'ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight', 'PageUp', 'PageDown', 'Home', 'End'].includes(event.key)) {
          event.preventDefault();
        }
        sendFrame(frame);
      };
      const onPaste = (event: ClipboardEvent) => {
        const text = event.clipboardData?.getData('text') ?? '';
        const frame = pasteFrame(text);
        if (frame) {
          event.preventDefault();
          sendFrame(frame);
        }
      };

      surface.addEventListener('pointermove', onPointerMove);
      surface.addEventListener('pointerdown', onPointerDown);
      surface.addEventListener('pointerup', onPointerUp);
      surface.addEventListener('pointercancel', onPointerUp);
      surface.addEventListener('keydown', onKeyDown);
      surface.addEventListener('paste', onPaste);
      surface.focus();
      return () => {
        surface.removeEventListener('pointermove', onPointerMove);
        surface.removeEventListener('pointerdown', onPointerDown);
        surface.removeEventListener('pointerup', onPointerUp);
        surface.removeEventListener('pointercancel', onPointerUp);
        surface.removeEventListener('keydown', onKeyDown);
        surface.removeEventListener('paste', onPaste);
      };
    }

    async function recover() {
      if (active.current !== attempt) return;
      const remaining = connectedAt !== undefined && performance.now() - connectedAt >= STABLE_AFTER_MS
        ? RETRIES : (retriesLeft ?? RETRIES);
      if (remaining === 0) {
        // WS 连续失败：退回 REST 轮询。画面还能看，输入不可用（由 fallback 标记）。
        // 先把这条连接的 socket / offline 监听收干净，再让 fallback 接管
        // `attempt.disconnect`（否则旧 socket 可能一直挂着）。
        const released = attempt.release;
        attempt.release = undefined;
        void releaseQuietly(released);
        connectedAt = undefined;
        attempt.stopWatching?.();
        attempt.disconnect?.();
        stopInput?.();
        startRestFallback(
          attempt,
          (fallback) => connected(fallback),
          (error) => finish({ status: 'error', message: formatApiErrorDetail(error) }),
        );
        setState({ status: 'connected', role, fallback: true });
        return;
      }
      const release = attempt.release;
      const pending: Attempt = { release };
      active.current = pending;
      attempt.stopWatching?.();
      attempt.disconnect?.();
      stopInput?.();
      setState({ status: 'reconnecting', role });
      await new Promise<void>((resolve) => {
        const timer = window.setTimeout(resolve, 500 * 2 ** (RETRIES - remaining));
        pending.disconnect = () => { window.clearTimeout(timer); resolve(); };
      });
      if (active.current !== pending) return;
      if (!await waitForOnline(30_000)) {
        if (active.current === pending) {
          active.current = null;
          setState({ status: 'error' });
        }
        return;
      }
      if (active.current !== pending) return;
      await releaseQuietly(release);
      if (active.current !== pending) return;
      active.current = null;
      // A reconnect may reacquire an empty lease, but never displaces another browser.
      void start(role, false, remaining - 1);
    }

    function closed(event: CloseEvent) {
      if (active.current !== attempt) return;
      if (event.code === 1008) finish({ status: 'revoked' });
      else if (event.code === 1000) finish({ status: 'closed' });
      else if (connectedAt !== undefined || retriesLeft !== undefined) void recover();
      else finish({ status: 'error' });
    }

    try {
      const session = await requestDesktop(computerId, role, takeover);
      attempt.release = () => releaseDesktop(computerId, session.session_id);
      // A late grant still needs releasing if the user navigates away while it is minted.
      if (active.current !== attempt) {
        void releaseQuietly(attempt.release);
        return;
      }
      if (retriesLeft === undefined) invalidateMachine(queryClient);
      if (!session.ws_url || session.transport !== 'screenshot') {
        // 旧部署 / 没有 WS 地址：直接走 REST 截图轮询。
        startRestFallback(
          attempt,
          (fallback) => connected(fallback),
          (error) => finish({ status: 'error', message: formatApiErrorDetail(error) }),
        );
        return;
      }
      const url = desktopSocketAddress(session.ws_url);
      const protocols = desktopProtocols(session.ticket);
      let socket: WebSocket;
      try {
        socket = new WebSocket(url, protocols);
      } catch {
        startRestFallback(
          attempt,
          (fallback) => connected(fallback),
          (error) => finish({ status: 'error', message: formatApiErrorDetail(error) }),
        );
        return;
      }
      attempt.socket = socket;
      const socketAttempt = attempt;
      socket.addEventListener('message', (event: MessageEvent<unknown>) => {
        if (active.current !== socketAttempt) return;
        const frame = parseServerFrame(event.data);
        if (!frame) return;
        if (frame.type === 'ready') {
          // ready 只确认会话/角色；首帧到了才把状态切到 connected。
          return;
        }
        if (frame.type === 'frame') {
          frameSize.current = { width: frame.width, height: frame.height };
          if (picture.current) picture.current.src = `data:image/png;base64,${frame.png_b64}`;
          connected();
          return;
        }
        if (frame.type === 'ping') {
          send({ type: 'pong' });
          return;
        }
        if (frame.type === 'error') {
          if (frame.code === 'desktop_session_ended') finish({ status: 'closed' });
          else if (frame.code === 'desktop_read_only') finish({ status: 'revoked' });
          // 输入级错误（限流 / 参数）不打断画面。
        }
      });
      socket.addEventListener('close', closed);
      socket.addEventListener('error', () => {
        // 浏览器随后一定派发 close；这里不重复 recover，避免两条重连路径。
      });
      attempt.disconnect = () => {
        stopInput?.();
        socket.close();
        if (picture.current) picture.current.removeAttribute('src');
      };
    } catch (error) {
      const status = apiErrorStatus(error);
      if (apiErrorObject(error)?.code === 'desktop_busy') {
        finish({ status: 'busy', role });
      } else if (retriesLeft !== undefined && (status === null || status >= 500)) {
        void recover();
      } else {
        finish({ status: 'error', message: formatApiErrorDetail(error) });
      }
    }
  }

  function connect(role: DesktopRole, takeover = false) {
    return start(role, takeover);
  }

  function disconnect() {
    dispose();
    setState({ status: 'idle' });
  }

  return { state, vnc, picture, connect, disconnect };
}
