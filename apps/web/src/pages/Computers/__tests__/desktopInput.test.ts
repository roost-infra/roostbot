import { describe, expect, it } from 'vitest';

import {
  keyboardFrameForEvent,
  mapPointerToFrame,
  mouseFrame,
  pasteFrame,
} from '../desktopInput';

describe('desktop input frames', () => {
  it('maps pointer coordinates through the object-contain letterbox', () => {
    // 1000x500 的元素里放 800x800 的帧：内容区是 500x500，左右各 250 黑边。
    const point = mapPointerToFrame(500, 250, { left: 0, top: 0, width: 1000, height: 500 }, { width: 800, height: 800 });
    expect(point).toEqual({ x: 400, y: 400 });
    // 左侧黑边不产生越界坐标。
    expect(mapPointerToFrame(100, 250, { left: 0, top: 0, width: 1000, height: 500 }, { width: 800, height: 800 })).toBeNull();
    // 右下角边界夹到 width-1 / height-1。
    expect(mapPointerToFrame(750, 500, { left: 0, top: 0, width: 1000, height: 500 }, { width: 800, height: 800 })).toEqual({ x: 799, y: 799 });
  });

  it('omits button on move and includes it on click', () => {
    expect(mouseFrame('move', { x: 1, y: 2 })).toEqual({ type: 'mouse', action: 'move', x: 1, y: 2 });
    expect(mouseFrame('click', { x: 1, y: 2 }, 'right', true)).toEqual({
      type: 'mouse', action: 'click', x: 1, y: 2, button: 'right', double: true,
    });
  });

  it('turns modifier chords into combo and plain keys into key', () => {
    expect(keyboardFrameForEvent({ key: 'c', ctrlKey: true, altKey: false, shiftKey: false, metaKey: false, repeat: false })).toEqual({
      type: 'keyboard', action: 'combo', keys: 'ctrl+c',
    });
    expect(keyboardFrameForEvent({ key: 'Enter', ctrlKey: false, altKey: false, shiftKey: false, metaKey: false, repeat: false })).toEqual({
      type: 'keyboard', action: 'key', key: 'Enter',
    });
    expect(keyboardFrameForEvent({ key: 'Shift', ctrlKey: false, altKey: false, shiftKey: true, metaKey: false, repeat: false })).toBeNull();
  });

  it('uses type only for pasted text', () => {
    expect(pasteFrame('hello\n')).toEqual({ type: 'keyboard', action: 'type', text: 'hello' });
    expect(pasteFrame('\n')).toBeNull();
  });
});
