/**
 * The A-share contribution's registration contract (ADR 0019 + ADR 0030): every
 * widget type is owned by the `ashare-dashboard` plugin, so switching the
 * plugin off removes them, and the `ashare` preset is made of exactly them.
 */
import { describe, expect, it } from 'vitest';
import '../index';
import { listWidgets, widgetPlugin } from '../framework/WidgetRegistry';
import { PRESETS_META, getPreset } from '../presets';
import { ASHARE_WIDGET_TYPES } from '../ashare';

describe('ashare-dashboard contribution', () => {
  it('owns the batch-1, batch-2 and P1-A widget types', () => {
    for (const type of ASHARE_WIDGET_TYPES) {
      expect(widgetPlugin(type), type).toBe('ashare-dashboard');
    }
    expect(ASHARE_WIDGET_TYPES).toEqual([
      'ashare.indices',
      'ashare.watchlistBoard',
      'ashare.agentDesk',
      'ashare.health',
      'ashare.breadth',
      'ashare.moversBoard',
      'ashare.sectorHeat',
      'ashare.volumeSurge',
      'ashare.technicals',
      'ashare.limitPools',
      'ashare.sentiment',
      'ashare.unusual',
      'ashare.comboRisk',
    ]);
  });

  it('hides its widgets when the plugin is off and shows them when on', () => {
    const off = listWidgets(new Set());
    const on = listWidgets(new Set(['ashare-dashboard']));
    for (const type of ASHARE_WIDGET_TYPES) {
      expect(off.some((widget) => widget.type === type), type).toBe(false);
      expect(on.some((widget) => widget.type === type), type).toBe(true);
    }
    // A core widget is unaffected either way.
    expect(off.some((widget) => widget.type === 'agent.conversation')).toBe(true);
  });

  it('marks the ashare preset as plugin-contributed', () => {
    expect(PRESETS_META.find((preset) => preset.id === 'ashare')?.pluginId).toBe('ashare-dashboard');
  });

  it('the ashare preset is the A-share contribution on one screen', () => {
    const preset = getPreset('ashare');
    expect(preset.widgets.map((widget) => widget.type).sort()).toEqual([...ASHARE_WIDGET_TYPES].sort());
  });

  it('the ashare preset carries no TradingView (US) embeds', () => {
    const preset = getPreset('ashare');
    expect(preset.widgets.some((widget) => widget.type.startsWith('tv.'))).toBe(false);
    expect(preset.widgets.some((widget) => widget.type === 'tv.stock-heatmap')).toBe(false);
  });
});
