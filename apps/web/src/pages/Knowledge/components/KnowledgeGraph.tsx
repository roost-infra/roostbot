/**
 * The vault graph: notes, the symbols and sectors they name, and the links
 * between them, drawn as an SVG.
 *
 * P1 keeps this dependency-free (no cytoscape/d3): the vault is small and the
 * layout in `utils/graph.ts` is deterministic, so a plain `<svg>` is enough and
 * nothing new rides the first-load budget. A note node opens its note through
 * the same `?note=` address the tree uses.
 *
 * Filters are sent to the server, not applied to a client-side copy: the index
 * is the source of the graph, and `symbol`/`sector` pick the subgraph before it
 * is serialised.
 */
import { useMemo, useState, type FormEvent } from 'react';
import { useTranslation } from 'react-i18next';
import { useQuery } from '@tanstack/react-query';
import { RefreshCw } from 'lucide-react';

import { queryKeys } from '@/lib/queryKeys';
import { readVaultGraph, type VaultGraph } from '../utils/api';
import { graphNodePath, layoutVaultGraph, type GraphNodeKind } from '../utils/graph';

const KIND_LABEL_KEY: Record<GraphNodeKind, string> = {
  note: 'knowledge.graph.legendNote',
  symbol: 'knowledge.graph.legendSymbol',
  sector: 'knowledge.graph.legendSector',
};

function shortLabel(label: string): string {
  return label.length > 14 ? `${label.slice(0, 13)}…` : label;
}

/** The presentational graph; `GraphPane` below adds the query and filters. */
export function KnowledgeGraph({
  graph,
  onOpenNote,
}: {
  graph: VaultGraph;
  onOpenNote: (path: string) => void;
}) {
  const { t } = useTranslation();
  const layout = useMemo(() => layoutVaultGraph(graph), [graph]);

  if (layout.nodes.length === 0) {
    return (
      <div className="knowledge-graph-empty">
        <p>{t('knowledge.graph.empty')}</p>
        <p className="knowledge-graph-hint">{t('knowledge.graph.emptyHint')}</p>
      </div>
    );
  }

  return (
    <div className="knowledge-graph">
      <svg
        className="knowledge-graph-svg"
        viewBox={`0 0 ${layout.width} ${layout.height}`}
        role="img"
        aria-label={t('knowledge.graph.title')}
      >
        <g className="knowledge-graph-edges">
          {layout.edges.map(({ edge, from, to }) => (
            <line
              key={`${edge.source}->${edge.target}:${edge.kind ?? ''}`}
              className={`knowledge-graph-edge is-${edge.kind ?? 'wikilink'}`}
              x1={from.x}
              y1={from.y}
              x2={to.x}
              y2={to.y}
            />
          ))}
        </g>
        <g className="knowledge-graph-nodes">
          {layout.nodes.map((node) => {
            const path = node.kind === 'note' ? graphNodePath(node) : null;
            const open = path ? () => onOpenNote(path) : undefined;
            return (
              <g
                key={node.id}
                className={`knowledge-graph-node is-${node.kind}`}
                transform={`translate(${node.x} ${node.y})`}
                role={open ? 'button' : undefined}
                tabIndex={open ? 0 : undefined}
                aria-label={open ? node.label : undefined}
                onClick={open}
                onKeyDown={
                  open
                    ? (event) => {
                        if (event.key === 'Enter' || event.key === ' ') {
                          event.preventDefault();
                          open();
                        }
                      }
                    : undefined
                }
              >
                <circle r={node.radius} />
                <text y={node.radius + 12} textAnchor="middle">
                  {shortLabel(node.label)}
                </text>
              </g>
            );
          })}
        </g>
      </svg>

      <div className="knowledge-graph-legend">
        {(['note', 'sector', 'symbol'] as const).map((kind) => (
          <span key={kind} className={`knowledge-graph-legend-item is-${kind}`}>
            <span className="knowledge-graph-dot" aria-hidden="true" />
            {t(KIND_LABEL_KEY[kind])}
          </span>
        ))}
        <span className="knowledge-graph-count">
          {t('knowledge.graph.counts', { nodes: layout.nodes.length, edges: layout.edges.length })}
        </span>
      </div>
    </div>
  );
}

/** `view=graph`: the graph plus the filters that scope it. */
export default function GraphPane({ onOpenNote }: { onOpenNote: (path: string) => void }) {
  const { t } = useTranslation();
  const [draft, setDraft] = useState({ symbol: '', sector: '', depth: '2' });
  const [applied, setApplied] = useState<{ symbol?: string; sector?: string; depth?: number }>({});

  const { data, isPending, isError, refetch } = useQuery({
    queryKey: queryKeys.knowledge.graph(applied),
    queryFn: () => readVaultGraph(applied),
  });

  const submit = (event: FormEvent) => {
    event.preventDefault();
    const depth = Number.parseInt(draft.depth, 10);
    setApplied({
      symbol: draft.symbol.trim() || undefined,
      sector: draft.sector.trim() || undefined,
      depth: Number.isFinite(depth) && depth > 0 ? depth : undefined,
    });
  };

  return (
    <div className="knowledge-graph-pane">
      <form className="knowledge-graph-filters" onSubmit={submit}>
        <label>
          <span>{t('knowledge.graph.symbol')}</span>
          <input
            value={draft.symbol}
            placeholder="600519.SH"
            onChange={(event) => setDraft((prev) => ({ ...prev, symbol: event.target.value }))}
          />
        </label>
        <label>
          <span>{t('knowledge.graph.sector')}</span>
          <input
            value={draft.sector}
            placeholder={t('knowledge.graph.sectorPlaceholder')}
            onChange={(event) => setDraft((prev) => ({ ...prev, sector: event.target.value }))}
          />
        </label>
        <label>
          <span>{t('knowledge.graph.depth')}</span>
          <input
            type="number"
            min={1}
            max={5}
            value={draft.depth}
            onChange={(event) => setDraft((prev) => ({ ...prev, depth: event.target.value }))}
          />
        </label>
        <button type="submit" className="knowledge-graph-apply">
          {t('knowledge.graph.apply')}
        </button>
      </form>

      <div className="knowledge-graph-body">
        {isPending ? (
          <p className="knowledge-context-status">{t('knowledge.graph.loading')}</p>
        ) : isError ? (
          <div className="knowledge-context-status">
            <span>{t('knowledge.graph.failed')}</span>
            <button type="button" className="knowledge-link-button" onClick={() => void refetch()}>
              <RefreshCw size={12} aria-hidden="true" />
              {t('knowledge.retry')}
            </button>
          </div>
        ) : (
          <KnowledgeGraph graph={data} onOpenNote={onOpenNote} />
        )}
      </div>
    </div>
  );
}
