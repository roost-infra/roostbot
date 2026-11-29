/**
 * Which inline cards survive a collapsed turn is a product decision, not a
 * consequence of `INLINE_ARTIFACT_MAP`. The two lists sit in different files
 * and a new tool adds to the map, so without this the split drifts silently:
 * a card would start persisting, or stop, because someone registered a
 * renderer. The rule being pinned is that outcomes stay and lookups fold.
 */
import { describe, it, expect } from 'vitest';
import { blockVisible, projectMessageContent } from '../contentProjection';
import { INLINE_ARTIFACT_MAP } from '../../charts/InlineArtifactCards';
import type { CompactArtifactRenderBlock } from '../buildRenderBlocks';
import type { MessageRecord } from '../types';

const RETAINED = [
  'preview_url', 'chart_annotation', 'order_receipt', 'message_delivery', 'artifact_comment',
  // The market cards are read after the turn ends, not looked up during it.
  'quote', 'stock_prices', 'market_overview', 'market_indices', 'sector_performance',
];

/** The market group the split keeps, in the order a watch reads. */
const MARKET = ['quote', 'stock_prices', 'market_overview', 'market_indices', 'sector_performance'];

/** What a type's card needs to draw at all: a reply names its comment. */
const FIELDS: Record<string, Record<string, unknown>> = {
  artifact_comment: { artifact_id: 'art-1', comment_id: 'cmt-1', number: 1 },
};

/** A settled turn with one inline artifact card per type, in order. */
function projectionOf(artifactTypes: string[]) {
  const message = {
    id: 'a0',
    role: 'assistant',
    content: 'Done.',
    contentType: 'text',
    contentSegments: [
      ...artifactTypes.map((_, i) => ({ type: 'tool_call', toolCallId: `t${i}`, order: i })),
      { type: 'text', content: 'Done.', order: artifactTypes.length },
    ],
    reasoningProcesses: {},
    toolCallProcesses: Object.fromEntries(artifactTypes.map((type, i) => [`t${i}`, {
      toolName: 'some_tool',
      toolCall: { id: `t${i}`, name: 'some_tool', args: {} },
      toolCallResult: { artifact: { type, ...FIELDS[type] } },
      order: i,
    }])),
  } as unknown as MessageRecord;
  return projectMessageContent(message);
}

/** A settled turn whose only non-text block is one inline artifact card. */
function roleOf(artifactType: string): string | undefined {
  const projection = projectionOf([artifactType]);
  const block = projection.blocks.find((b) => b.type === 'compact_artifact');
  expect(block, `no compact_artifact block for ${artifactType}`).toBeDefined();
  return projection.roles.get(block!.key);
}

/** The artifact types a collapsed turn still draws, in block order. */
function shownOnCollapsed(artifactTypes: string[]): string[] {
  const projection = projectionOf(artifactTypes);
  return projection.blocks.flatMap((block) => block.type === 'compact_artifact'
    && blockVisible(projection, block, 'collapsed', true)
    ? [(block as CompactArtifactRenderBlock).card?.type ?? ''] : []);
}

describe('what survives a collapsed turn', () => {
  it.each(RETAINED)('keeps %s, which is an outcome rather than a lookup', (type) => {
    expect(roleOf(type)).toBe('retain');
  });

  it.each(Object.keys(INLINE_ARTIFACT_MAP).filter((t) => !RETAINED.includes(t)))(
    'folds %s away with the rest of the working',
    (type) => {
      expect(roleOf(type)).toBe('process');
    },
  );
});

describe('a market card after the turn ends', () => {
  it('draws without the reader opening the working process', () => {
    // The reported bug: the card was visible while the turn streamed
    // (`fold: live` draws everything) and vanished once it settled, which is
    // exactly this call.
    expect(shownOnCollapsed(MARKET)).toEqual(MARKET);
  });

  it('draws beside the lookups it was found with, which stay folded', () => {
    expect(shownOnCollapsed([...MARKET, 'stock_screener', 'sec_filing'])).toEqual(MARKET);
  });

  it('leaves the long tables in the working', () => {
    // A screener result and a filing are pages of table: the fold is what
    // keeps them out of the standing transcript.
    expect(shownOnCollapsed(['stock_screener', 'sec_filing', 'options_chain', 'market_movers'])).toEqual([]);
  });
});
