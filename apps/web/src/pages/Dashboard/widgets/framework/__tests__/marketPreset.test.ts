import { describe, it, expect } from 'vitest';
import {
  matchingPresetId,
  withMarketPreset,
  PRESET_HISTORY_CAP,
} from '../marketPreset';
import { reconcileLayouts } from '../reconcile';
import { getWidget } from '../WidgetRegistry';
import { getPreset, PRESETS_META, defaultLayout, type PresetId } from '../../presets';
import { DASHBOARD_PREFS_VERSION, type DashboardPrefs } from '../../types';
// Side-effect: register every widget so `getWidget` can report each cell's
// bounds and whether its height is content-driven.
import '../../index';

const ALL_PRESET_IDS = PRESETS_META.map((meta) => meta.id);

/** A saved copy of a shipped preset, as the dashboard stores one. */
function savedPreset(id: PresetId, extra: Partial<DashboardPrefs> = {}): DashboardPrefs {
  return { ...getPreset(id), version: DASHBOARD_PREFS_VERSION, ...extra };
}

function types(prefs: DashboardPrefs): string[] {
  return prefs.widgets.map((widget) => widget.type).sort();
}

describe('matchingPresetId', () => {
  it('recognizes every shipped preset, whatever ids were generated for it', () => {
    for (const id of ALL_PRESET_IDS) {
      expect(matchingPresetId(savedPreset(id)), id).toBe(id);
    }
    // The unsaved default renames ids to `default-<type>`; that is still the
    // shipped layout, not a reader edit. (Only the presets `defaultLayout` is
    // the first screen of have unique types; the rest never arrive this way.)
    for (const id of ['assistant', 'morning-brief', 'ashare'] as const) {
      expect(matchingPresetId({ ...defaultLayout(id), version: DASHBOARD_PREFS_VERSION }), id).toBe(id);
    }
  });

  it('reads the grid’s own writeback — bounds and fitted heights — as unedited', () => {
    // On mount the grid writes min/max bounds into every cell and locks a
    // fit-to-content cell's height to its measured content. Neither is a
    // reader edit, so a preset must still match after that write lands.
    for (const id of ALL_PRESET_IDS) {
      const preset = getPreset(id);
      const typeById = new Map(preset.widgets.map((widget) => [widget.id, widget.type]));
      const layouts: DashboardPrefs['layouts'] = {};
      for (const [bp, items] of Object.entries(preset.layouts)) {
        layouts[bp as 'lg' | 'md'] = (items ?? []).map((item) => {
          const def = getWidget(typeById.get(item.i) ?? '');
          return {
            ...item,
            h: def?.fitToContent ? def.minSize.h : item.h,
            minW: def?.minSize.w,
            minH: def?.fitToContent ? def.minSize.h : undefined,
            maxW: def?.maxSize?.w,
            maxH: def?.fitToContent ? def.minSize.h : undefined,
          };
        });
      }
      expect(matchingPresetId({ widgets: preset.widgets, layouts, version: DASHBOARD_PREFS_VERSION }), id).toBe(id);
    }
  });

  it('refuses a layout the reader moved', () => {
    const moved = savedPreset('morning-brief');
    moved.layouts.lg = (moved.layouts.lg ?? []).map((cell, index) =>
      index === 0 ? { ...cell, x: cell.x + 1 } : cell,
    );
    expect(matchingPresetId(moved)).toBeNull();
  });

  it('refuses a layout the reader resized', () => {
    const preset = savedPreset('trader');
    // trader's charts are not fit-to-content, so their height is reader-owned.
    const chart = preset.widgets.find((widget) => widget.type === 'chart.symbol');
    if (!chart) throw new Error('trader preset has no chart');
    preset.layouts.lg = (preset.layouts.lg ?? []).map((cell) =>
      cell.i === chart.id ? { ...cell, h: cell.h + 2 } : cell,
    );
    expect(matchingPresetId(preset)).toBeNull();
  });

  it('refuses a layout the reader added to, removed from or reconfigured', () => {
    const added = savedPreset('assistant');
    added.widgets = [...added.widgets, { id: 'extra', type: 'news.feed', config: {} }];
    expect(matchingPresetId(added)).toBeNull();

    const removed = savedPreset('assistant');
    removed.widgets = removed.widgets.slice(1);
    removed.layouts = {
      lg: (removed.layouts.lg ?? []).filter((cell) => cell.i === removed.widgets[0].id),
      md: (removed.layouts.md ?? []).filter((cell) => cell.i === removed.widgets[0].id),
    };
    expect(matchingPresetId(removed)).toBeNull();

    const reconfigured = savedPreset('ashare');
    reconfigured.widgets = reconfigured.widgets.map((widget) =>
      widget.type === 'ashare.technicals' ? { ...widget, config: { symbol: '000001.SZ' } } : widget,
    );
    expect(matchingPresetId(reconfigured)).toBeNull();
  });

  it('refuses a layout that no longer places every widget', () => {
    // reconcile auto-places the missing cell at the bottom, which is not the
    // shipped layout — a half-written layout must not read as "untouched".
    const prefs = savedPreset('assistant');
    const dropped = prefs.widgets[1].id;
    prefs.layouts.lg = (prefs.layouts.lg ?? []).filter((cell) => cell.i !== dropped);
    expect(matchingPresetId(prefs)).toBeNull();
  });

  it('refuses a malformed layout that references a widget it does not have', () => {
    const prefs = savedPreset('assistant');
    prefs.layouts.lg = [...(prefs.layouts.lg ?? []), { i: 'ghost', x: 0, y: 0, w: 4, h: 4 }];
    expect(matchingPresetId(prefs)).toBeNull();
  });

  it('refuses a layout where two same-type cells traded places', () => {
    // Both chart widgets keep their configs, so only pairing a config with the
    // other's geometry reveals the reader's move.
    const swapped = savedPreset('trader');
    const [first, second] = swapped.widgets
      .filter((widget) => widget.type === 'chart.symbol')
      .map((widget) => widget.id);
    for (const bp of ['lg', 'md'] as const) {
      swapped.layouts[bp] = (swapped.layouts[bp] ?? []).map((cell) =>
        cell.i === first ? { ...cell, i: second } : cell.i === second ? { ...cell, i: first } : cell,
      );
    }
    expect(matchingPresetId(swapped)).toBeNull();
  });

  it('normalizes clamped preset cells exactly as it normalizes saved ones', () => {
    // A preset cell that reaches the grid already reconciled must be
    // comparable to the saved copy the grid wrote back, not to the raw factory.
    for (const id of ALL_PRESET_IDS) {
      const preset = getPreset(id);
      const layouts = reconcileLayouts(preset.widgets, preset.layouts);
      expect(matchingPresetId({ widgets: preset.widgets, layouts, version: DASHBOARD_PREFS_VERSION }), id).toBe(id);
    }
  });
});

describe('withMarketPreset', () => {
  const SEED = { asharePresetAvailable: true };

  it('applies the A-share board on the first A-share switch over an untouched preset', () => {
    const old = savedPreset('morning-brief', { market: 'us' });
    const next = withMarketPreset(old, 'cn', SEED);
    expect(next.market).toBe('cn');
    expect(next.marketSeeded).toEqual({ cn: true });
    expect(types(next)).toEqual(types(getPreset('ashare')));
    // The previous layout is the one an existing preset undo restores.
    expect(next.history?.[0]?.widgets.map((widget) => widget.id)).toEqual(
      old.widgets.map((widget) => widget.id),
    );
  });

  it('does not re-apply on a later switch, and never applies a US preset', () => {
    const seeded = withMarketPreset(savedPreset('morning-brief', { market: 'us' }), 'cn', SEED);
    const seededIds = seeded.widgets.map((widget) => widget.id);
    const toUs = withMarketPreset(seeded, 'us', SEED);
    expect(toUs.market).toBe('us');
    expect(toUs.widgets.map((widget) => widget.id)).toEqual(seededIds);
    expect(toUs.history?.length).toBe(seeded.history?.length);

    const backToCn = withMarketPreset(toUs, 'cn', SEED);
    expect(backToCn.market).toBe('cn');
    expect(backToCn.widgets.map((widget) => widget.id)).toEqual(seededIds);
    expect(backToCn.history?.length).toBe(seeded.history?.length);
  });

  it('leaves a reader-arranged layout alone and does not consume the one-time seed', () => {
    const custom = savedPreset('trader', { market: 'us' });
    custom.layouts.lg = (custom.layouts.lg ?? []).map((cell, index) =>
      index === 0 ? { ...cell, y: cell.y + 3 } : cell,
    );
    const next = withMarketPreset(custom, 'cn', SEED);
    expect(next.market).toBe('cn');
    expect(next.marketSeeded).toBeUndefined();
    expect(next.widgets.map((widget) => widget.id)).toEqual(custom.widgets.map((widget) => widget.id));
    expect(next.history).toBeUndefined();
  });

  it('only remembers the seed when the reader is already on the A-share board', () => {
    const board = savedPreset('ashare', { market: 'us' });
    const next = withMarketPreset(board, 'cn', SEED);
    expect(next.widgets.map((widget) => widget.id)).toEqual(board.widgets.map((widget) => widget.id));
    expect(next.history).toBeUndefined();
    expect(next.marketSeeded).toEqual({ cn: true });
  });

  it('does not seed while the A-share plugin is off', () => {
    const next = withMarketPreset(savedPreset('assistant', { market: 'us' }), 'cn', {
      asharePresetAvailable: false,
    });
    expect(next.market).toBe('cn');
    expect(next.marketSeeded).toBeUndefined();
    expect(types(next)).toEqual(types(getPreset('assistant')));
  });

  it('caps the presets history it pushes onto', () => {
    const old = savedPreset('trader', {
      market: 'us',
      history: Array.from({ length: PRESET_HISTORY_CAP }, (_, index) => ({
        widgets: [{ id: `old-${index}`, type: 'news.feed', config: {} }],
        layouts: {},
      })),
    });
    const next = withMarketPreset(old, 'cn', SEED);
    expect(next.history?.length).toBe(PRESET_HISTORY_CAP);
    expect(next.history?.[0]?.widgets.map((widget) => widget.id)).toEqual(
      old.widgets.map((widget) => widget.id),
    );
  });
});
