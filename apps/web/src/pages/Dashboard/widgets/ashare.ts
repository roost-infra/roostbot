// The ashare-dashboard page plugin's dashboard contribution (ADR 0019).
// Separate from the core widgets so the plugin owns them and the dashboard can
// decide whether to register them; batch 1 ships the four widgets that need no
// new backend endpoint.
import './definitions/AshareIndicesWidget';
import './definitions/AshareWatchlistBoardWidget';
import './definitions/AshareAgentDeskWidget';
import './definitions/AshareHealthWidget';
import './definitions/AshareBreadthWidget';
import './definitions/AshareMoversBoardWidget';
import './definitions/AshareSectorHeatWidget';
import './definitions/AshareVolumeSurgeWidget';
import './definitions/AshareTechnicalsWidget';
import './definitions/AshareLimitPoolsWidget';
import './definitions/AshareSentimentWidget';
import './definitions/AshareUnusualWidget';
import './definitions/AshareComboRiskWidget';
import { setWidgetPlugin } from './framework/WidgetRegistry';

/**
 * Widgets owned by the ashare-dashboard plugin. The registration names are
 * fixed by ADR 0019 and are not to be renamed. Batch 1 shipped the four
 * widgets that needed no new endpoint; batch 2 adds the five that read
 * `/ashare/*` (breadth / rank / sectors / volume-surge) and the indicators
 * endpoint. P1-A (ADR 0030) adds the push2ex pools, the sentiment aggregate
 * and the unusual tape; `ashare.comboRisk` reads the watchlist as one book
 * (#172).
 */
export const ASHARE_WIDGET_TYPES = [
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
] as const;

export function registerAshareDashboard(): void {
  setWidgetPlugin(ASHARE_WIDGET_TYPES, 'ashare-dashboard');
}

registerAshareDashboard();
