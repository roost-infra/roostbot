/**
 * A deterministic layout for the vault graph.
 *
 * No force simulation and no layout dependency: the graph is a small
 * note↔symbol↔sector map, and a stable ring per kind is easier to read than a
 * physics settle — the same vault draws the same picture on every open, and a
 * node does not jump when one note is saved. Notes sit on the outside (they are
 * the many), sectors in the middle and symbols nearest the centre, so an edge
 * from a note to a stock visibly crosses the sector it belongs to.
 */
import type { VaultGraph, VaultGraphEdge, VaultGraphNode } from './api';

export const GRAPH_WIDTH = 820;
export const GRAPH_HEIGHT = 520;
const CENTER_X = GRAPH_WIDTH / 2;
const CENTER_Y = GRAPH_HEIGHT / 2;

export type GraphNodeKind = 'note' | 'symbol' | 'sector';

export interface PositionedNode extends VaultGraphNode {
  kind: GraphNodeKind;
  x: number;
  y: number;
  radius: number;
}

export interface PositionedEdge {
  edge: VaultGraphEdge;
  from: PositionedNode;
  to: PositionedNode;
}

export interface GraphLayout {
  width: number;
  height: number;
  nodes: PositionedNode[];
  edges: PositionedEdge[];
}

const RING: Record<GraphNodeKind, number> = {
  note: 224,
  sector: 146,
  symbol: 76,
};

const NODE_RADIUS: Record<GraphNodeKind, number> = {
  note: 6,
  sector: 7,
  symbol: 8,
};

/** The node's kind, from an explicit `kind`, then `type`, then its id prefix. */
export function graphNodeKind(node: VaultGraphNode): GraphNodeKind {
  const explicit = (node.kind ?? '').toLowerCase();
  if (explicit === 'note' || explicit === 'symbol' || explicit === 'sector') return explicit;
  // The id prefix names the node's role; `type` is the note's frontmatter kind
  // (`entity`, `daily`, …) and only decides when there is no prefix.
  const prefix = node.id.split(':')[0]?.toLowerCase();
  if (prefix === 'note' || prefix === 'symbol' || prefix === 'sector') return prefix;
  const type = (node.type ?? '').toLowerCase();
  if (type === 'sector') return 'sector';
  if (type === 'symbol' || type === 'stock' || type === 'entity') return 'symbol';
  return 'note';
}

/** A note node's vault path, from its `path` or its `note:<path>` id. */
export function graphNodePath(node: VaultGraphNode): string | null {
  if (node.path) return node.path;
  const prefix = node.id.split(':')[0];
  if (prefix === 'note' || prefix === 'path') return node.id.slice(node.id.indexOf(':') + 1);
  if (graphNodeKind(node) !== 'note') return null;
  // An id that is already a vault path (`entities/x.md`).
  return node.id.includes('/') || /\.md$/i.test(node.id) ? node.id : null;
}

export function layoutVaultGraph(graph: VaultGraph): GraphLayout {
  const groups: Record<GraphNodeKind, VaultGraphNode[]> = { note: [], sector: [], symbol: [] };
  for (const node of graph.nodes) groups[graphNodeKind(node)].push(node);

  const positioned: PositionedNode[] = [];
  (['note', 'sector', 'symbol'] as const).forEach((kind) => {
    const ring = groups[kind];
    ring.forEach((node, index) => {
      // Start at twelve o'clock and go clockwise; a single node sits at the top.
      const angle = -Math.PI / 2 + (index / Math.max(1, ring.length)) * Math.PI * 2;
      positioned.push({
        ...node,
        kind,
        x: CENTER_X + Math.cos(angle) * RING[kind],
        y: CENTER_Y + Math.sin(angle) * RING[kind],
        radius: NODE_RADIUS[kind],
      });
    });
  });

  const byId = new Map(positioned.map((node) => [node.id, node]));
  const edges: PositionedEdge[] = [];
  for (const edge of graph.edges) {
    const from = byId.get(edge.source);
    const to = byId.get(edge.target);
    if (from && to) edges.push({ edge, from, to });
  }

  return { width: GRAPH_WIDTH, height: GRAPH_HEIGHT, nodes: positioned, edges };
}
