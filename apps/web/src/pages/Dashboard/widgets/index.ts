// Importing each module registers its widget as a side effect.
import './core';
// The market-center plugin's dashboard contribution registers its widgets and
// marks them owned by the plugin; the dashboard filters them when it is off.
import './market';
// The A-share board's contribution, owned by ashare-dashboard and filtered the
// same way (ADR 0019).
import './ashare';

export { listWidgets, listWidgetsByCategory, getWidget, widgetPlugin } from './framework/WidgetRegistry';
