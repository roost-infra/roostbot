/**
 * The region switch and the one-time A-share seed (issue #171).
 *
 * The header's `A 股 / 美股` switch is a data-region choice, not a layout
 * choice: switching regions must not throw away a layout the reader arranged.
 * The one exception is the first time a reader who never touched a shipped
 * layout asks for A-shares — the US-first presets are useless with A-share
 * symbols, so that untouched layout gives way to the A-share board once. After
 * that the region only moves the data.
 *
 * "Never touched" is decided structurally: the saved widgets and cells must
 * still be exactly a shipped preset's. Ids are regenerated on every preset
 * read and the grid writes its own derived fields into the layout (min/max
 * bounds, a fitted cell's height), so only the reader-owned parts are
 * compared — see {@link normalizedSignature}.
 */
import { reconcileLayouts } from './reconcile';
import { getWidget } from './WidgetRegistry';
import { getPreset, PRESETS_META, type PresetId } from '../presets';
import type { DashboardMarket } from '../../utils/markets';
import type { BreakpointKey, DashboardPrefs, RGLItem, WidgetInstance } from '../types';

/** How many prior layouts a preset swap keeps for undo (oldest falls off). */
export const PRESET_HISTORY_CAP = 3;

const MATCHED_BREAKPOINTS: readonly BreakpointKey[] = ['lg', 'md'];

/** A JSON-shaped string with sorted object keys, so equal values compare equal. */
function stableStringify(value: unknown): string {
  if (Array.isArray(value)) return `[${value.map(stableStringify).join(',')}]`;
  if (value && typeof value === 'object') {
    const record = value as Record<string, unknown>;
    return `{${Object.keys(record)
      .sort()
      .map((key) => `${JSON.stringify(key)}:${stableStringify(record[key])}`)
      .join(',')}}`;
  }
  return JSON.stringify(value) ?? 'null';
}

/**
 * A widget's stored config in the shape its own schema loads it into. The load
 * boundary sanitizes saved configs, so a config that only gained schema
 * defaults must not read as a reader edit; canonicalizing both sides cancels
 * that drift out.
 */
function canonicalConfig(widget: WidgetInstance): string {
  const schema = getWidget(widget.type)?.configSchema;
  if (!schema) return stableStringify(widget.config);
  const parsed = schema.safeParse(widget.config);
  return stableStringify(parsed.success ? parsed.data : widget.config);
}

/**
 * The reader-owned content of a layout: which widgets are placed, what each
 * shows, and where. The grid writes `minW`/`minH`/`maxW`/`maxH` back from the
 * widget definitions on mount, and a `fitToContent` cell's height is measured
 * from its content, so neither says anything about the reader; both are
 * normalized away. Ids are regenerated on every preset read and are dropped
 * with them.
 */
function normalizedSignature(
  widgets: readonly WidgetInstance[],
  layouts: DashboardPrefs['layouts'],
): string | null {
  const widgetById = new Map(widgets.map((widget) => [widget.id, widget]));
  // A cell whose widget is gone can only come from a hand-edited or otherwise
  // malformed record. `reconcileLayouts` would silently drop it and leave the
  // signature looking like the shipped preset, so refuse the layout first.
  for (const bp of MATCHED_BREAKPOINTS) {
    for (const item of layouts[bp] ?? []) {
      if (!widgetById.has(item.i)) return null;
    }
  }
  // Normalize both a shipped preset and stored prefs the same way: reconcile
  // clamps a preset cell that exceeds its widget's bounds exactly as it clamps
  // the saved copy, so a bound change does not read as a reader edit either.
  const reconciled = reconcileLayouts([...widgets], layouts);
  const parts: string[] = [];
  for (const bp of MATCHED_BREAKPOINTS) {
    const cells: string[] = [];
    for (const item of reconciled[bp] ?? []) {
      const widget = widgetById.get(item.i);
      // A cell for a widget that is gone cannot be part of a shipped preset's
      // signature; the stored copy is malformed or hand-edited.
      if (widget === undefined) return null;
      cells.push(cellSignature(widget, item));
    }
    parts.push(`${bp}:${cells.sort().join(';')}`);
  }
  return parts.join('/');
}

/**
 * One placed cell: the widget (type + config, in its schema-canonical shape)
 * and its reader-owned geometry. Derived layout fields are dropped.
 */
function cellSignature(widget: WidgetInstance, item: RGLItem): string {
  // A fit-to-content cell's height belongs to the content, not the reader.
  const fitToContent = getWidget(widget.type)?.fitToContent === true;
  return `${widget.type}:${canonicalConfig(widget)}|${item.x},${item.y},${item.w}${
    fitToContent ? '' : `,${item.h}`
  }`;
}

/**
 * The shipped preset whose layout the saved prefs still are, or null when the
 * reader has arranged their own (any dragged, resized, added, removed or
 * re-configured cell disqualifies every preset).
 */
export function matchingPresetId(prefs: DashboardPrefs): PresetId | null {
  const saved = normalizedSignature(prefs.widgets, prefs.layouts);
  if (saved === null) return null;
  for (const meta of PRESETS_META) {
    const preset = getPreset(meta.id);
    if (normalizedSignature(preset.widgets, preset.layouts) === saved) return meta.id;
  }
  return null;
}

export interface MarketSwitchOptions {
  /**
   * Whether the A-share board's page plugin is on. With it off the seeded
   * widgets would all be filtered out, so the switch only moves the region.
   */
  asharePresetAvailable: boolean;
}

/**
 * The next prefs for a region switch: always record the region, and the first
 * time A-shares is chosen over an untouched shipped layout, take the A-share
 * board instead (keeping the previous layout for the existing preset undo).
 *
 * The seed is skipped — and not marked as done — when the reader has their own
 * layout: a later reset to a shipped preset may still seed on the next switch.
 * Switching back to US never applies a preset.
 */
export function withMarketPreset(
  prefs: DashboardPrefs,
  market: DashboardMarket,
  options: MarketSwitchOptions,
): DashboardPrefs {
  const next: DashboardPrefs = { ...prefs, market };
  if (market !== 'cn' || prefs.marketSeeded?.cn === true) return next;
  if (!options.asharePresetAvailable) return next;
  const matched = matchingPresetId(prefs);
  if (matched === null) return next;
  next.marketSeeded = { ...prefs.marketSeeded, cn: true };
  // A reader already on the A-share board needs nothing applied; remembering
  // the seed is enough, and it keeps one visit from remounting every widget.
  if (matched === 'ashare') return next;
  const preset = getPreset('ashare');
  return {
    ...next,
    widgets: preset.widgets,
    layouts: preset.layouts,
    history: [
      { widgets: prefs.widgets, layouts: prefs.layouts },
      ...(prefs.history ?? []),
    ].slice(0, PRESET_HISTORY_CAP),
  };
}
