/**
 * Which saved widgets a dashboard may draw.
 *
 * Two gates, both fail-closed: the page plugin that owns a widget, and any
 * feature flag the widget declares. A hidden widget is not mounted at all (its
 * data hooks never run, so no request goes to an unconfigured upstream); the
 * saved layout keeps its cell, so turning the plugin/feature back on restores
 * it where it was.
 */
import { isFeatureEnabled } from '@/hooks/useFeatures';
import { getWidget, widgetPlugin } from './WidgetRegistry';
import type { FeatureState } from '@/types/api';
import type { WidgetInstance } from '../types';

export interface WidgetVisibility {
  /** Page plugins the reader has enabled. */
  enabledPlugins: ReadonlySet<string>;
  /** The effective feature flags; undefined while they load, which reads off. */
  features: FeatureState[] | undefined;
}

export function isWidgetVisible(widget: WidgetInstance, { enabledPlugins, features }: WidgetVisibility): boolean {
  const owner = widgetPlugin(widget.type);
  if (owner && !enabledPlugins.has(owner)) return false;
  const required = getWidget(widget.type)?.requiredFeature;
  return !required || isFeatureEnabled(features, required);
}

export function filterVisibleWidgets(
  widgets: WidgetInstance[],
  visibility: WidgetVisibility,
): WidgetInstance[] {
  return widgets.filter((widget) => isWidgetVisible(widget, visibility));
}
