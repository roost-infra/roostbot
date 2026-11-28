/**
 * 桌面键鼠输入 → WS 帧。
 *
 * 纯函数放在这里，是为了让坐标映射 / 修饰键 / 帧形状能离网单测（`__tests__`）。
 * `useDesktopSession` 只负责 DOM 事件、节流与 socket.send。
 */

export interface FrameSize {
  width: number;
  height: number;
}

export interface RectLike {
  left: number;
  top: number;
  width: number;
  height: number;
}

export interface Point {
  x: number;
  y: number;
}

export type MouseAction = 'move' | 'click' | 'down' | 'up';
export type MouseButton = 'left' | 'right' | 'middle';

export interface MouseFrame {
  type: 'mouse';
  action: MouseAction;
  x: number;
  y: number;
  button?: MouseButton;
  double?: boolean;
}

export interface KeyboardFrame {
  type: 'keyboard';
  action: 'type' | 'key' | 'combo';
  text?: string;
  key?: string;
  keys?: string;
  modifiers?: string[];
}

/**
 * 把浏览器坐标映射到**帧像素**。
 *
 * 画面用 `object-contain` 渲染：两侧 / 上下可能有黑边。映射必须按内容区
 * （letterbox 之后）算，不能直接按元素矩形拉伸，否则点击位置会偏。
 * 点在黑边上返回 `null`（不往远端发一个越界坐标）。
 */
export function mapPointerToFrame(
  clientX: number,
  clientY: number,
  rect: RectLike,
  frame: FrameSize,
): Point | null {
  if (frame.width <= 0 || frame.height <= 0) return null;
  const scale = Math.min(rect.width / frame.width, rect.height / frame.height);
  if (!(scale > 0)) return null;
  const contentWidth = frame.width * scale;
  const contentHeight = frame.height * scale;
  const contentLeft = rect.left + (rect.width - contentWidth) / 2;
  const contentTop = rect.top + (rect.height - contentHeight) / 2;
  if (
    clientX < contentLeft ||
    clientX > contentLeft + contentWidth ||
    clientY < contentTop ||
    clientY > contentTop + contentHeight
  ) {
    return null;
  }
  const x = Math.round((clientX - contentLeft) / scale);
  const y = Math.round((clientY - contentTop) / scale);
  return {
    x: Math.min(Math.max(x, 0), Math.max(frame.width - 1, 0)),
    y: Math.min(Math.max(y, 0), Math.max(frame.height - 1, 0)),
  };
}

export function mouseFrame(
  action: MouseAction,
  point: Point,
  button: MouseButton = 'left',
  double = false,
): MouseFrame {
  const frame: MouseFrame = { type: 'mouse', action, x: point.x, y: point.y };
  if (action !== 'move') frame.button = button;
  if (action === 'click' && double) frame.double = true;
  return frame;
}

const MODIFIER_KEYS = new Set(['Control', 'Alt', 'Shift', 'Meta']);

function modifiersOf(event: Pick<KeyboardEvent, 'ctrlKey' | 'altKey' | 'shiftKey' | 'metaKey'>): string[] {
  const modifiers: string[] = [];
  if (event.ctrlKey) modifiers.push('ctrl');
  if (event.altKey) modifiers.push('alt');
  if (event.shiftKey) modifiers.push('shift');
  if (event.metaKey) modifiers.push('cmd');
  return modifiers;
}

/**
 * `keydown` → 键盘帧。
 *
 * - 修饰键单独按下 → `null`（等真正的键）；
 * - 带修饰键 → `combo`（例如 `ctrl+c`；服务端转成 Daltona 的 `keyboard/hotkey`）；
 * - 普通键 → `key`（服务端转成 `keyboard/key`）。
 *
 * 这里**不**用 `type`：`keydown` 已经逐键到达，再发 `type` 会重复输入；
 * 粘贴路径才用 `type`（见 `pasteFrame`）。
 */
export function keyboardFrameForEvent(
  event: Pick<
    KeyboardEvent,
    'key' | 'ctrlKey' | 'altKey' | 'shiftKey' | 'metaKey' | 'repeat'
  >,
): KeyboardFrame | null {
  if (event.repeat) return null;
  if (MODIFIER_KEYS.has(event.key)) return null;
  const modifiers = modifiersOf(event);
  if (modifiers.length > 0) {
    return {
      type: 'keyboard',
      action: 'combo',
      keys: [...modifiers, normalizeKey(event.key)].join('+'),
    };
  }
  return { type: 'keyboard', action: 'key', key: normalizeKey(event.key) };
}

/**
 * 浏览器 `key` 的少数别名收敛成稳定的键名：`" "` / `Escape` / 方向键在不同
 * 平台上的 `KeyboardEvent.key` 拼法不同，服务端只做长度与控制字符校验，其余
 * 名字（`Enter`、`a`、`F5`…）原样转发，不改大小写语义。
 */
export function normalizeKey(key: string): string {
  if (key === ' ') return 'space';
  if (key === 'Escape') return 'escape';
  if (key === 'ArrowUp') return 'up';
  if (key === 'ArrowDown') return 'down';
  if (key === 'ArrowLeft') return 'left';
  if (key === 'ArrowRight') return 'right';
  return key;
}

/** 粘贴 / 输入法提交的整段文本。 */
export function pasteFrame(text: string): KeyboardFrame | null {
  const trimmed = text.replace(/[\r\n]+$/, '');
  if (!trimmed) return null;
  return { type: 'keyboard', action: 'type', text: trimmed };
}
