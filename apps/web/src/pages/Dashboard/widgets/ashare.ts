// The ashare-dashboard page plugin's dashboard contribution (ADR 0019).
// Separate from the core widgets so the plugin owns them and the dashboard can
// decide whether to register them; batch 1 ships the four widgets that need no
// new backend endpoint.
import './definitions/AshareIndicesWidget';
import './definitions/AshareWatchlistBoardWidget';
import './definitions/AshareAgentDeskWidget';
import './definitions/AshareHealthWidget';
import { setWidgetPlugin } from './framework/WidgetRegistry';

/**
 * Widgets owned by the ashare-dashboard plugin. The registration names are
 * fixed by ADR 0019 and are not to be renamed; batch 2 appends
 * `ashare.breadth`, `ashare.moversBoard`, `ashare.sectorHeat`,
 * `ashare.volumeSurge`, `ashare.technicals` and `ashare.comboRisk` here once
 * their endpoints land.
 */
export const ASHARE_WIDGET_TYPES = [
  'ashare.indices',
  'ashare.watchlistBoard',
  'ashare.agentDesk',
  'ashare.health',
] as const;

export function registerAshareDashboard(): void {
  setWidgetPlugin(ASHARE_WIDGET_TYPES, 'ashare-dashboard');
}

registerAshareDashboard();
