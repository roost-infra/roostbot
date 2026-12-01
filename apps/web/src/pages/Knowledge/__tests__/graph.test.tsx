// @vitest-environment jsdom
/**
 * The graph view's two faces: an empty vault explains itself, and a linked
 * vault draws note↔symbol↔sector nodes whose note nodes open their note.
 */
import { afterEach, beforeAll, describe, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';

import '@/test/domEnv';
import i18n, { initI18n } from '@/i18n';
import enUS from '@/locales/en-US.json';
import zhCN from '@/locales/zh-CN.json';
import { KnowledgeGraph } from '../components/KnowledgeGraph';
import { layoutVaultGraph, GRAPH_WIDTH, GRAPH_HEIGHT } from '../utils/graph';

beforeAll(async () => {
  await initI18n({ 'en-US': { translation: enUS }, 'zh-CN': { translation: zhCN } });
  await i18n.changeLanguage('en-US');
});

afterEach(() => cleanup());

describe('knowledge graph', () => {
  it('explains an empty graph instead of drawing a blank canvas', () => {
    render(<KnowledgeGraph graph={{ nodes: [], edges: [] }} onOpenNote={() => undefined} />);
    expect(screen.getByText(/no connections yet/i)).toBeInTheDocument();
    expect(screen.queryByRole('img')).not.toBeInTheDocument();
  });

  it('draws note, symbol and sector nodes with their edges', () => {
    const onOpenNote = vi.fn();
    const { container } = render(
      <KnowledgeGraph
        graph={{
          nodes: [
            { id: 'note:entities/600519.md', label: '贵州茅台', kind: 'note', path: 'entities/600519.md' },
            { id: 'symbol:600519.SH', label: '600519.SH', kind: 'symbol' },
            { id: 'sector:白酒', label: '白酒', kind: 'sector' },
          ],
          edges: [
            { source: 'note:entities/600519.md', target: 'symbol:600519.SH', kind: 'symbol' },
            { source: 'note:entities/600519.md', target: 'sector:白酒', kind: 'sector' },
          ],
        }}
        onOpenNote={onOpenNote}
      />,
    );

    expect(screen.getByRole('img', { name: /graph/i })).toBeInTheDocument();
    expect(screen.getByText('贵州茅台')).toBeInTheDocument();
    expect(screen.getByText('600519.SH')).toBeInTheDocument();
    expect(screen.getByText('白酒')).toBeInTheDocument();
    expect(container.querySelectorAll('.knowledge-graph-edge').length).toBe(2);
    expect(screen.getByText(/3 nodes · 2 edges/i)).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: '贵州茅台' }));
    expect(onOpenNote).toHaveBeenCalledWith('entities/600519.md');
  });

  it('lays nodes out deterministically inside the viewbox', () => {
    const graph = {
      nodes: [
        { id: 'note:a.md', label: 'A', kind: 'note' },
        { id: 'note:b.md', label: 'B', kind: 'note' },
        { id: 'symbol:600519.SH', label: '600519.SH', kind: 'symbol' },
      ],
      edges: [{ source: 'note:a.md', target: 'note:b.md' }],
    };
    const first = layoutVaultGraph(graph);
    const second = layoutVaultGraph(graph);
    expect(first.nodes.map((node) => [node.x, node.y])).toEqual(second.nodes.map((node) => [node.x, node.y]));
    for (const node of first.nodes) {
      expect(node.x).toBeGreaterThanOrEqual(0);
      expect(node.x).toBeLessThanOrEqual(GRAPH_WIDTH);
      expect(node.y).toBeGreaterThanOrEqual(0);
      expect(node.y).toBeLessThanOrEqual(GRAPH_HEIGHT);
    }
    expect(first.edges).toHaveLength(1);
  });
});
