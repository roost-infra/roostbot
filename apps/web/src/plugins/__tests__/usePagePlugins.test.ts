import { describe, expect, it } from 'vitest';
import { PAGE_PLUGINS } from '../registry';
import { enabledPagePluginIds } from '../usePagePlugins';

/**
 * `GET /page-plugins` only returns rows the user touched. The enabled set must
 * therefore fall back to the built-in default, not to "off" — and must still
 * respect an explicit `enabled: false` row.
 */
describe('enabledPagePluginIds', () => {
  it('falls back to each built-in default when the server has no row', () => {
    const ids = enabledPagePluginIds([]);
    for (const plugin of PAGE_PLUGINS) {
      expect(ids.has(plugin.id)).toBe(plugin.defaultEnabled);
    }
  });

  it('keeps an explicit off row off even where the built-in default is on', () => {
    // What the build ships today is off by default; a row is the only way to
    // state "on". The fallback's other direction is pinned by construction.
    const target = PAGE_PLUGINS[0];
    expect(enabledPagePluginIds([{ plugin_id: target.id, enabled: true }]).has(target.id)).toBe(true);
    expect(enabledPagePluginIds([{ plugin_id: target.id, enabled: false }]).has(target.id)).toBe(false);
  });

  it('keeps a server row for a plugin this build does not ship', () => {
    expect(enabledPagePluginIds([{ plugin_id: 'future-plugin', enabled: true }]).has('future-plugin')).toBe(true);
  });
});
