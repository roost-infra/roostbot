// The knowledge-vault plugin's dashboard contribution (ADR 0020).
// `knowledge.base` stays a core widget: it predates the vault page and browses
// the same files from the dashboard. These two are the vault's own pair.
import './definitions/KnowledgeRecentWidget';
import './definitions/KnowledgeRelatedStockWidget';
import { setWidgetPlugin } from './framework/WidgetRegistry';

/**
 * Widgets owned by the knowledge-vault plugin (ADR 0020 §4). The ids are
 * fixed by the ADR; P1's graph/backlink widgets would join this list.
 */
export const KNOWLEDGE_WIDGET_TYPES = [
  'knowledge.recent',
  'knowledge.relatedStock',
] as const;

export function registerKnowledgeVault(): void {
  setWidgetPlugin(KNOWLEDGE_WIDGET_TYPES, 'knowledge-vault');
}

registerKnowledgeVault();
