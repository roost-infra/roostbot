/**
 * The knowledge-vault contribution's registration contract (ADR 0020 §4): the
 * vault's two dashboard widgets are owned by the `knowledge-vault` plugin, so
 * switching the plugin off removes them, while `knowledge.base` stays core.
 */
import { describe, expect, it } from 'vitest';
import '../index';
import { listWidgets, widgetPlugin } from '../framework/WidgetRegistry';
import { PAGE_PLUGINS } from '@/plugins/registry';
import { KNOWLEDGE_WIDGET_TYPES } from '../knowledge';

describe('knowledge-vault contribution', () => {
  it('owns the two vault widget types and leaves knowledge.base core', () => {
    for (const type of KNOWLEDGE_WIDGET_TYPES) {
      expect(widgetPlugin(type), type).toBe('knowledge-vault');
    }
    expect(KNOWLEDGE_WIDGET_TYPES).toEqual(['knowledge.recent', 'knowledge.relatedStock']);
    expect(widgetPlugin('knowledge.base')).toBeUndefined();
  });

  it('ships an enabled plugin with no page of its own', () => {
    const plugin = PAGE_PLUGINS.find((candidate) => candidate.id === 'knowledge-vault');
    expect(plugin?.defaultEnabled).toBe(true);
    expect(plugin?.pages).toEqual([]);
  });

  it('hides its widgets when the plugin is off and shows them when on', () => {
    const off = listWidgets(new Set());
    const on = listWidgets(new Set(['knowledge-vault']));
    for (const type of KNOWLEDGE_WIDGET_TYPES) {
      expect(off.some((widget) => widget.type === type), type).toBe(false);
      expect(on.some((widget) => widget.type === type), type).toBe(true);
    }
    // The older dashboard browse widget is core and unaffected either way.
    expect(off.some((widget) => widget.type === 'knowledge.base')).toBe(true);
  });
});
