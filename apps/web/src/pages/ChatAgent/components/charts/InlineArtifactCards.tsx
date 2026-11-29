import type React from 'react';
import { readTypedTicker } from '@/lib/marketUtils';
import type { InlineCardProps } from './cardReaders';
import { InlineAutomationCard } from './InlineAutomationCards';
import { InlinePreviewCard } from './InlinePreviewCard';
import { ArtifactCommentReplyCard } from '../artifactComments/ArtifactCommentReplyLine';
import { InlineChartAnnotationCard } from './InlineChartAnnotationCard';
import { InlineQuoteCard } from './InlineQuoteCard';
import { InlineStockPriceCard } from './InlineStockPriceCard';
import { InlineCompanyOverviewCard } from './InlineCompanyOverviewCard';
import {
  InlineMarketIndicesCard,
  InlineMarketOverviewCard,
  InlineSectorPerformanceCard,
} from './InlineMarketCards';
import { InlineStockScreenerCard } from './InlineScreenerCard';
import { InlineOptionsChainCard } from './InlineOptionsChainCard';
import { InlineMarketMoversCard } from './InlineMarketMoversCard';
import { InlineSecFilingCard } from './InlineSecFilingCard';
import { InlineWebSearchCard } from './InlineWebSearchCard';
import { OrderReceiptCard } from '../mcp/OrderReceiptCard';
import { MessageDeliveryCard } from '../messaging/MessageDeliveryCard';
import {
  InlineBotCard,
  InlineKnowledgeNoteCard,
  InlineKnowledgeNotesCard,
  InlineRoomCard,
} from './InlineKnowledgeRoomBotCards';

export const INLINE_ARTIFACT_TOOLS = new Set([
  'get_daily_prices',
  'get_stock_daily_prices',
  'get_company_overview',
  'get_quote',
  // Composite tool, renders InlineMarketOverviewCard, which nests the legacy
  // indices + sector cards. Requires the `market_overview` entry in
  // INLINE_ARTIFACT_MAP (ActivityBlock.tsx / MessageList.tsx). Unlike the other
  // cards, InlineMarketOverviewCard never returns null, a completed
  // get_market_overview call routed here always renders (the unknown-region
  // error path falls back to a minimal region card rather than nothing).
  'get_market_overview',
  // Legacy names (pre-consolidation), kept for SSE replay of historical threads
  'get_market_indices',
  'get_sector_performance',
  'get_sec_filing',
  'screen_stocks',
  // Both draw a card for an error too, so a failed lookup keeps its place.
  'get_options_chain',
  'get_market_movers',
  'check_automations',
  'create_automation',
  'GetPreviewUrl',
  'WebSearch',
  'draw_chart_annotation',
  // Knowledge-base / room / bot results, whose cards live below with the data
  // they read. They draw from their artifact; a result that carried none
  // falls back to the preview card `cardArtifactOf` builds.
  'list_knowledge_notes',
  'read_knowledge_note',
  'read_room',
  'post_to_room',
  'list_bots',
  'create_bot',
]);

/**
 * The card type a tool's artifact carries, or the preview card a call with no
 * artifact of its own falls back to. The types are the contract a future
 * backend artifact follows; the fallback keeps a result readable meanwhile.
 */
export const PREVIEW_CARD_TYPES: Readonly<Record<string, string>> = {
  list_knowledge_notes: 'knowledge_notes',
  read_knowledge_note: 'knowledge_note',
  read_room: 'room_messages',
  post_to_room: 'room_post',
  list_bots: 'bots',
  create_bot: 'bot_created',
};

// ─── Artifact-type dispatch ─────────────────────────────────────────

/**
 * Maps an artifact `type` to its inline card component. Single source of truth
 * for both the activity timeline (ActivityBlock) and the message list
 * (MessageList), a new inline card is registered here (plus its tool-name gate
 * in INLINE_ARTIFACT_TOOLS) rather than in each surface separately. Both
 * surfaces pass the call's arguments as `toolArgs`; a card that needs only its
 * artifact ignores them.
 */
export const INLINE_ARTIFACT_MAP: Record<string, React.ComponentType<InlineCardProps>> = {
  stock_prices: InlineStockPriceCard,
  company_overview: InlineCompanyOverviewCard,
  quote: InlineQuoteCard,
  market_indices: InlineMarketIndicesCard,
  sector_performance: InlineSectorPerformanceCard,
  market_overview: InlineMarketOverviewCard,
  sec_filing: InlineSecFilingCard,
  stock_screener: InlineStockScreenerCard,
  options_chain: InlineOptionsChainCard,
  market_movers: InlineMarketMoversCard,
  automations: InlineAutomationCard,
  preview_url: InlinePreviewCard,
  artifact_comment: ArtifactCommentReplyCard,
  web_search: InlineWebSearchCard,
  chart_annotation: InlineChartAnnotationCard,
  order_receipt: OrderReceiptCard,
  message_delivery: MessageDeliveryCard,
  knowledge_notes: InlineKnowledgeNotesCard,
  knowledge_note: InlineKnowledgeNoteCard,
  room_messages: InlineRoomCard,
  room_post: InlineRoomCard,
  bots: InlineBotCard,
  bot_created: InlineBotCard,
};

/**
 * The compact cards whose data is a price, and so read better as the live
 * chart. An overview is prose and fundamentals: the chart is a neighbour of
 * that, not a bigger view of it, so its card opens the result itself.
 */
const CHART_CARD_TYPES = new Set(['quote', 'stock_prices']);

/** The symbol whose live chart a card opens, or null for a card about no one stock. */
export function chartSymbolOf(artifact: Record<string, unknown> | null | undefined): string | null {
  if (!artifact || !CHART_CARD_TYPES.has(artifact.type as string)) return null;
  // A symbol no chart tab would take falls back to the result, rather than
  // opening the panel on nothing.
  if (typeof artifact.symbol === 'string') return readTypedTicker(artifact.symbol);
  // A one-symbol quote says its symbol in the row alone on artifacts stored
  // before the backend stamped the top level (and through an older backend).
  // That card is still about that one stock, so it opens the chart too; a
  // multi-symbol quote keeps the detail fallback.
  if (artifact.type === 'quote') {
    const quotes = artifact.quotes;
    if (Array.isArray(quotes) && quotes.length === 1) {
      const symbol = (quotes[0] as { symbol?: unknown } | null)?.symbol;
      if (typeof symbol === 'string') return readTypedTicker(symbol);
    }
  }
  return null;
}

/**
 * What a click on a card does: a card about one stock opens that stock's live
 * chart, and every other card falls back to the raw tool result. Either way the
 * tool-call row beside the card stays the way to the result itself.
 */
export function openCardTarget(
  artifact: Record<string, unknown> | null | undefined,
  onOpenChart: ((spec: { symbol: string }) => void) | null | undefined,
  fallback: () => void,
): void {
  const symbol = chartSymbolOf(artifact);
  if (symbol && onOpenChart) onOpenChart({ symbol });
  else fallback();
}

/** A tool result as both render sites hold it: the artifact the tool sent,
 *  and the preview text when it sent none. */
export interface ToolResultLike {
  artifact?: unknown;
  content?: unknown;
}

function asObject(value: unknown): Record<string, unknown> | null {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
    ? value as Record<string, unknown>
    : null;
}

/** A complete JSON object in the preview text; a truncated one is not. */
function parsedPreview(raw: string): Record<string, unknown> | null {
  if (!raw.startsWith('{')) return null;
  try {
    return asObject(JSON.parse(raw));
  } catch {
    return null;
  }
}

/**
 * The object a card draws for a completed call: the tool's own artifact when
 * it sent one, else the preview fallback the tool's name names — the parsed
 * preview when it is complete JSON, or the preview text alone. Callers pass
 * the result through this rather than reading `artifact` directly, so a tool
 * whose artifact is absent still draws a card instead of a bare row.
 */
export function cardArtifactOf(
  toolName: string | null | undefined,
  result: ToolResultLike | null | undefined,
  toolArgs?: Record<string, unknown>,
): Record<string, unknown> | null {
  const artifact = asObject(result?.artifact);
  if (artifact) {
    // A tool may name its artifact's type itself; otherwise its card's type is
    // the fallback, added without discarding the data the tool sent.
    if (typeof artifact.type === 'string' && INLINE_ARTIFACT_MAP[artifact.type]) return artifact;
    const type = toolName ? PREVIEW_CARD_TYPES[toolName] : undefined;
    return type ? { ...artifact, type } : artifact;
  }
  const type = toolName ? PREVIEW_CARD_TYPES[toolName] : undefined;
  if (!type) return null;
  const content = typeof result?.content === 'string' ? result.content.trim() : '';
  const parsed = content ? parsedPreview(content) : null;
  if (parsed) return { ...parsed, type };
  // `create_bot`'s preview names the bot but its id is in no field the card can
  // read; the name in the call's arguments is the identity it does hold.
  const fallback: Record<string, unknown> = { type };
  if (content) fallback.preview = content;
  if (typeof toolArgs?.path === 'string') fallback.path = toolArgs.path;
  if (typeof toolArgs?.room_id === 'string') fallback.room_id = toolArgs.room_id;
  if (toolName === 'create_bot' && typeof toolArgs?.name === 'string') fallback.name = toolArgs.name;
  // Nothing to draw: the ordinary completed row is the better fallback.
  if (!content && fallback.name === undefined) return null;
  return fallback;
}

/**
 * Whether a completed tool call has an artifact this build draws a card for.
 *
 * The artifact's own type is asked first, which is what lets a tool nobody can
 * enumerate register a card: a direct MCP tool is named
 * `mcp__<server>__<tool>`, one name per user per connection, so the name set
 * below could never hold it. The name set stays because it is also the gate a
 * tool passes before its artifact has arrived.
 */
export function isInlineArtifactReady(
  toolName: string | null | undefined,
  artifact: unknown,
): boolean {
  if (!artifact || typeof artifact !== 'object') return false;
  const type = (artifact as { type?: unknown }).type;
  if (typeof type === 'string' && INLINE_ARTIFACT_MAP[type]) return true;
  return INLINE_ARTIFACT_TOOLS.has(toolName || '');
}
