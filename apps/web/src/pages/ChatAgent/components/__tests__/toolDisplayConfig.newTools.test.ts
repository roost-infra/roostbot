// @vitest-environment node
/**
 * The tool cards the newer agent tools need: every name in the batch resolves
 * to a configured label + icon + a key both locales carry, and a market
 * result's `{summary, artifact}` answer prints its summary, not the envelope.
 */
import { describe, it, expect, vi } from 'vitest';
import { Wrench } from 'lucide-react';

// This module graph reaches the bars client, which loads `@/lib/supabase` and
// with it @supabase/realtime-js; that reads `window` at import and cannot load
// under a node environment. These tests cover pure readers, so the browser-only
// client is stubbed out rather than the pragma being dropped.
vi.mock('@/lib/supabase', () => ({ supabase: null }));
import type { TFn } from '@/lib/elapsed';
import enUS from '@/locales/en-US.json';
import zhCN from '@/locales/zh-CN.json';
import {
  TOOL_DISPLAY_CONFIG,
  getCompletedSummary,
  getDisplayName,
  getToolIcon,
} from '../toolDisplayConfig';

const TOOLS = [
  'get_quote',
  'get_daily_prices',
  'get_market_overview',
  'list_bots',
  'create_bot',
  'delegate_to_analyst',
  'report_to',
  'schedule_wakeup',
  'thread_status',
  'update_plan',
  'publish_artifact',
  'list_knowledge_notes',
  'read_knowledge_note',
  'write_knowledge_note',
  'search_knowledge_base',
  'list_rooms',
  'read_room',
  'post_to_room',
  'draw_chart_annotation',
  'manage_chart_annotations',
  'show_widget',
  'get_preview_url',
] as const;

const tIdentity = ((key: string) => key) as unknown as TFn;

const catalog = (catalogs: unknown, key: string): unknown => {
  const tool = (catalogs as { toolArtifact: { tool: Record<string, unknown> } }).toolArtifact.tool;
  return tool[key];
};

describe('new tool cards: labels, icons and translations', () => {
  it.each(TOOLS)('%s has a display name', (tool) => {
    const label = getDisplayName(tool, tIdentity);
    const config = TOOL_DISPLAY_CONFIG[tool];
    expect(config).toBeDefined();
    expect(label).toBe(`toolArtifact.tool.${config.i18nKey}`);
    expect(getDisplayName(tool)).not.toBe(tool);
  });

  it.each(TOOLS)('%s has an icon of its own', (tool) => {
    expect(getToolIcon(tool)).toBe(TOOL_DISPLAY_CONFIG[tool].icon);
    expect(getToolIcon(tool)).not.toBe(Wrench);
  });

  it.each(TOOLS)('%s carries the i18n key in both locales', (tool) => {
    const key = TOOL_DISPLAY_CONFIG[tool].i18nKey;
    expect(typeof catalog(enUS, key)).toBe('string');
    expect(typeof catalog(zhCN, key)).toBe('string');
    expect(catalog(enUS, key)).not.toBe('');
    expect(catalog(zhCN, key)).not.toBe('');
  });
});

/**
 * The two deliverables were renamed from camel to snake case (#184). A thread
 * recorded before the rename replays under the old spelling, and must read
 * exactly as a new one does — same label, same icon, same running line — rather
 * than falling back to the raw tool name.
 */
describe('the pre-rename spellings read as the new ones', () => {
  const RENAMED = [
    ['show_widget', 'ShowWidget'],
    ['get_preview_url', 'GetPreviewUrl'],
  ] as const;

  it.each(RENAMED)('%s and %s share one entry', (snake, camel) => {
    expect(TOOL_DISPLAY_CONFIG[camel]).toEqual(TOOL_DISPLAY_CONFIG[snake]);
    expect(getDisplayName(camel)).toBe(getDisplayName(snake));
    expect(getToolIcon(camel)).toBe(getToolIcon(snake));
  });

  it('names the widget by its title and the app by its port', () => {
    expect(getCompletedSummary('show_widget', { args: { title: 'Revenue mix' } })).toBe('Revenue mix');
    expect(getCompletedSummary('show_widget', { args: { html: '<p>hi</p>' } })).toBeNull();
    expect(getCompletedSummary('get_preview_url', { args: { port: 5173, title: 'Timeline' } })).toBe('Timeline');
    expect(getCompletedSummary('get_preview_url', { args: { port: 5173, path: '/app.html' } })).toBe(':5173/app.html');
    // A path that is not rooted is named by its last segment, like every other
    // path pill.
    expect(getCompletedSummary('get_preview_url', { args: { port: 5173, path: 'dist/app.html' } })).toBe(':5173/app.html');
  });
});

describe('market tool results show their summary', () => {
  it('reads the summary out of the content envelope', () => {
    const result = JSON.stringify({
      summary: 'NVDA 186.32 +1.23%\n数据时间：2026-11-28T02:00:00Z',
      artifact: { type: 'quote', quotes: [] },
    });
    expect(getCompletedSummary('get_quote', { args: { symbol: 'NVDA' } }, undefined, null, result))
      .toBe('NVDA 186.32 +1.23%');
  });

  it('keeps a preview that is already the summary line', () => {
    expect(getCompletedSummary('get_daily_prices', { args: { symbol: 'AMD' } }, undefined, null, 'AMD 101.23 +0.9%'))
      .toBe('AMD 101.23 +0.9%');
  });

  it('skips the summary header block to the first data line', () => {
    const summary = '# 市场概览\n时间轴：2026-11-28\n区间：1D\nSPY 550.10 +0.4%';
    expect(getCompletedSummary('get_market_overview', { args: {} }, undefined, null, summary))
      .toBe('SPY 550.10 +0.4%');
  });

  it('does not turn another tool’s answer into a pill', () => {
    expect(getCompletedSummary('thread_status', { args: {} }, undefined, null, '{"status":"idle"}')).toBeNull();
  });
});

describe('new tool results name their object', () => {
  it('uses the prose answer of a bot-directory call', () => {
    expect(getCompletedSummary('list_bots', { args: {} }, undefined, null, '3 个 Bot：Scout、Analyst、Ops'))
      .toBe('3 个 Bot：Scout、Analyst、Ops');
  });

  it('names the note a read/write touched, and the room a post went to', () => {
    expect(getCompletedSummary('read_knowledge_note', { args: { path: 'research/ai.md' } })).toBe('ai.md');
    expect(getCompletedSummary('write_knowledge_note', { args: { path: 'research/ai.md' } })).toBe('ai.md');
    expect(getCompletedSummary('read_room', { args: { room_id: 'room-1' } })).toBe('room-1');
    expect(getCompletedSummary('post_to_room', { args: { content: '第一条\n第二条' } })).toBe('第一条');
  });

  it('names the artifact and the wakeup time', () => {
    expect(getCompletedSummary('publish_artifact', { args: { path: 'artifacts/report.html' } })).toBe('report.html');
    expect(getCompletedSummary('publish_artifact', { args: { path: 'x.html', name: 'Weekly review' } })).toBe('Weekly review');
    expect(getCompletedSummary('schedule_wakeup', { args: { when: '2026-12-01T09:00:00+08:00' } }))
      .toBe('2026-12-01T09:00:00+08:00');
  });
});
