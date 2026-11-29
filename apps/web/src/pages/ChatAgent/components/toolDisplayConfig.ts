import type { LucideIcon } from 'lucide-react';
import {
  TrendingUp, Building2, BarChart3, PieChart, Search, Globe,
  FilePlus, FileText, FilePen, FolderSearch, SquareChevronRight, Wrench,
  Newspaper, Brain, User, FileBarChart, Clock, ClipboardList, Zap, Settings, Terminal,
  Sparkles, BookText, BookMarked, BookPlus, PenLine, Eye, Plug, Send, Contact, AlarmClock, Activity,
  Layers, ArrowUpDown, Reply, Bot, UserPlus, Waypoints, Share2, Library, NotebookText, MessagesSquare,
  LayoutTemplate, AppWindow,
} from 'lucide-react';
import {
  classifyAgentPath, topicFromMemoryKey, type AgentPathInfo, type UserDataEntity,
} from '../utils/agentPaths';
import { directToolDisplayName, parseDirectToolName, summarizeDirectToolArgs } from '../utils/directTools';
import { INTERVAL_LABEL } from '@/lib/bars';
import { LARGE_TOOL_RESULTS_PREFIX } from './filePanel/fileMeta';
import { messagingAppName, platformOf } from './messaging/messageDelivery';
import { quietArg, wakeupArgListed } from '../session/wakeupArgs';
import type { TFn } from '@/lib/elapsed';

interface ToolDisplayEntry {
  displayName: string;
  i18nKey: string;
  icon: LucideIcon;
}

interface ToolCallArgs {
  symbol?: string;
  query?: string;
  pattern?: string;
  url?: string;
  file_path?: string;
  filePath?: string;
  description?: string;
  name?: string;
  action?: string;
  /** Workspace-relative file path (`publish_artifact`, knowledge notes). */
  path?: string;
  /** Bot id or exact name (`delegate_to_analyst`). */
  bot?: string;
  /** The delegated task text. */
  task?: string;
  /** `schedule_wakeup` fire time, as the model wrote it. */
  when?: string;
  /** Room message body (`post_to_room`). */
  content?: string;
  /** Room id (`read_room`). */
  room_id?: string;
  /** `get_preview_url`: the port the app serves on, and the path on it. */
  port?: number;
  /** `get_preview_url` / `show_widget`: the label its card is titled with. */
  title?: string;
  [key: string]: unknown;
}

interface ToolCall {
  args?: ToolCallArgs;
  [key: string]: unknown;
}

interface TruncatedResultParsed {
  isTruncated: true;
  filePath: string | null;
  preview: string;
}

interface NotTruncatedResult {
  isTruncated: false;
  filePath?: undefined;
  preview?: undefined;
}

type ParseTruncatedResult = TruncatedResultParsed | NotTruncatedResult;

export const TOOL_DISPLAY_CONFIG: Record<string, ToolDisplayEntry> = {
  // Market Data
  get_daily_prices:         { displayName: 'Daily Prices',         i18nKey: 'stockPrices',         icon: TrendingUp },
  // Legacy name (pre-rename) — kept for SSE replay of historical threads
  get_stock_daily_prices:   { displayName: 'Stock Prices',         i18nKey: 'stockPrices',         icon: TrendingUp },
  get_company_overview:     { displayName: 'Company Overview',     i18nKey: 'companyOverview',     icon: Building2 },
  get_quote:                { displayName: 'Live Quotes',          i18nKey: 'liveQuotes',          icon: Zap },
  get_market_overview:      { displayName: 'Market Overview',      i18nKey: 'marketOverview',      icon: BarChart3 },
  // Legacy names (pre-consolidation) — kept for SSE replay of historical threads
  get_market_indices:       { displayName: 'Market Indices',       i18nKey: 'marketIndices',       icon: BarChart3 },
  get_sector_performance:   { displayName: 'Sector Performance',   i18nKey: 'sectorPerformance',   icon: PieChart },
  screen_stocks:            { displayName: 'Stock Screener',       i18nKey: 'stockScreener',       icon: Search },
  get_options_chain:        { displayName: 'Options Chain',        i18nKey: 'optionsChain',        icon: Layers },
  get_market_movers:        { displayName: 'Market Movers',        i18nKey: 'marketMovers',        icon: ArrowUpDown },
  // Market watch (live price injection) — one tool, action="watch"/"unwatch"
  watch_market:             { displayName: 'Watch Market',         i18nKey: 'watchMarket',         icon: Eye },
  // The agent's own follow-ups: set, cancel or list them, or end a check quietly
  schedule_wakeup:          { displayName: 'Wakeups',              i18nKey: 'scheduleWakeup',      icon: AlarmClock },
  // SEC
  get_sec_filing:           { displayName: 'SEC Filing',           i18nKey: 'secFiling',           icon: FileBarChart },
  // Web search / news
  get_entity_news:          { displayName: 'Entity News',          i18nKey: 'entityNews',          icon: Newspaper },
  search_tickers:           { displayName: 'Ticker Search',        i18nKey: 'tickerSearch',        icon: Search },
  // Fundamentals (MCP)
  get_financial_statements: { displayName: 'Financial Statements', i18nKey: 'financialStatements', icon: FileBarChart },
  get_financial_ratios:     { displayName: 'Financial Ratios',     i18nKey: 'financialRatios',     icon: FileBarChart },
  get_growth_metrics:       { displayName: 'Growth Metrics',       i18nKey: 'growthMetrics',       icon: TrendingUp },
  get_historical_valuation: { displayName: 'Valuation History',    i18nKey: 'valuationHistory',    icon: BarChart3 },
  // Price Data (MCP)
  get_stock_data:           { displayName: 'Stock Data',           i18nKey: 'stockData',           icon: TrendingUp },
  get_asset_data:           { displayName: 'Asset Data',           i18nKey: 'assetData',           icon: TrendingUp },
  // User Data: retired tools, kept so threads that called them still render
  get_user_data:            { displayName: 'User Data',            i18nKey: 'userData',            icon: User },
  update_user_data:         { displayName: 'Update Data',          i18nKey: 'updateData',          icon: User },
  remove_user_data:         { displayName: 'Remove Data',          i18nKey: 'removeData',          icon: User },
  // Core tools
  Bash:                     { displayName: 'Bash',                 i18nKey: 'bash',                icon: Terminal },
  Glob:                     { displayName: 'Glob',                 i18nKey: 'glob',                icon: FolderSearch },
  Grep:                     { displayName: 'Grep',                 i18nKey: 'grep',                icon: Search },
  WebSearch:                { displayName: 'Web Search',           i18nKey: 'webSearch',           icon: Globe },
  WebFetch:                 { displayName: 'Web Fetch',            i18nKey: 'webFetch',            icon: Newspaper },
  Write:                    { displayName: 'Write',                i18nKey: 'write',               icon: FilePlus },
  Read:                     { displayName: 'Read',                 i18nKey: 'read',                icon: FileText },
  Edit:                     { displayName: 'Edit',                 i18nKey: 'edit',                icon: FilePen },
  ExecuteCode:              { displayName: 'Execute Code',         i18nKey: 'executeCode',         icon: SquareChevronRight },
  think_tool:               { displayName: 'Thinking',             i18nKey: 'thinking',            icon: Brain },
  // Background subagent management
  TaskOutput:               { displayName: 'Task Output',          i18nKey: 'taskOutput',          icon: ClipboardList },
  // What will report back to the thread; it replaced BashOutput, whose calls
  // in older threads keep the generic row they always had.
  ThreadStatus:             { displayName: 'Thread Status',        i18nKey: 'threadStatus',        icon: Activity },
  // Automations
  check_automations:        { displayName: 'Automations',          i18nKey: 'automations',         icon: Clock },
  create_automation:        { displayName: 'Create Automation',    i18nKey: 'createAutomation',    icon: Zap },
  manage_automation:        { displayName: 'Manage Automation',    i18nKey: 'manageAutomation',    icon: Settings },
  // Chart annotation
  draw_chart_annotation:    { displayName: 'Annotate Chart',       i18nKey: 'annotateChart',       icon: PenLine },
  manage_chart_annotations: { displayName: 'Manage Annotations',   i18nKey: 'manageAnnotations',   icon: Settings },
  // Messaging
  send_message:             { displayName: 'Send Message',         i18nKey: 'sendMessage',         icon: Send },
  list_message_targets:     { displayName: 'Message Targets',      i18nKey: 'messageTargets',      icon: Contact },
  // The bot's own collaboration surface: a message to another bot of its
  // workspace, and closing an assignment it was given.
  send_bot_message:         { displayName: 'Message Bot',          i18nKey: 'sendBotMessage',      icon: Send },
  report_to:                { displayName: 'Report Back',          i18nKey: 'reportTo',            icon: Reply },
  // Bot directory + delegation: the hand-off tools a bot uses to staff its
  // own workspace and give an analyst the work.
  list_bots:                { displayName: 'Bots',                 i18nKey: 'listBots',            icon: Bot },
  create_bot:               { displayName: 'Create Bot',           i18nKey: 'createBot',           icon: UserPlus },
  delegate_to_analyst:      { displayName: 'Delegate',             i18nKey: 'delegateToAnalyst',   icon: Waypoints },
  // The thread's own state and the turn's plan; `thread_status` is the snake_case
  // tool name (the capital-T `ThreadStatus` above is the legacy row spelling).
  thread_status:            { displayName: 'Thread Status',        i18nKey: 'threadStatus',        icon: Activity },
  update_plan:              { displayName: 'Plan',                 i18nKey: 'updatePlan',          icon: ClipboardList },
  // Publishing a workspace file as a shareable artifact.
  publish_artifact:         { displayName: 'Publish Artifact',     i18nKey: 'publishArtifact',     icon: Share2 },
  // The two ways a turn shows something without writing it to the workspace: an
  // HTML widget drawn inline in the transcript, and a dev server the reader
  // opens in the panel. Neither is a file, so neither reads as one.
  show_widget:              { displayName: 'Inline Widget',        i18nKey: 'showWidget',          icon: LayoutTemplate },
  get_preview_url:          { displayName: 'Preview App',          i18nKey: 'getPreviewUrl',       icon: AppWindow },
  // Legacy names (pre-rename) — kept for SSE replay of historical threads
  ShowWidget:               { displayName: 'Inline Widget',        i18nKey: 'showWidget',          icon: LayoutTemplate },
  GetPreviewUrl:            { displayName: 'Preview App',          i18nKey: 'getPreviewUrl',       icon: AppWindow },
  // Long-term notes (the knowledge base).
  list_knowledge_notes:     { displayName: 'Knowledge Notes',      i18nKey: 'listKnowledgeNotes',  icon: Library },
  read_knowledge_note:      { displayName: 'Read Note',            i18nKey: 'readKnowledgeNote',   icon: NotebookText },
  write_knowledge_note:     { displayName: 'Write Note',           i18nKey: 'writeKnowledgeNote',  icon: NotebookText },
  search_knowledge_base:    { displayName: 'Search Notes',         i18nKey: 'searchKnowledgeBase', icon: Search },
  // Shared rooms: the group conversation the thread's bot reads and posts to.
  list_rooms:               { displayName: 'Rooms',                i18nKey: 'listRooms',           icon: MessagesSquare },
  read_room:                { displayName: 'Read Room',            i18nKey: 'readRoom',            icon: MessagesSquare },
  post_to_room:             { displayName: 'Post to Room',         i18nKey: 'postToRoom',          icon: Send },
};

// Single source of truth for "what tool name indicates a file
// write/edit/read?" — these are the only tool decorators registered in the
// agent (see src/ptc_agent/agent/tools/file_ops.py: @tool("Read"),
// @tool("Write"), @tool("Edit")). Used by classifyFromArgs and categorizeTool.
const FILE_WRITE_TOOLS = new Set(['Write', 'Edit']);
const FILE_READ_TOOLS = new Set(['Read']);
const FILE_PATH_TOOLS = new Set([...FILE_WRITE_TOOLS, ...FILE_READ_TOOLS]);

/** Classifies the file_path arg for Read/Write/Edit. Returns null for all other tools. */
function classifyFromArgs(toolName: string, args: ToolCallArgs | undefined, root?: string | null): AgentPathInfo | null {
  if (!args) return null;
  if (!FILE_PATH_TOOLS.has(toolName)) return null;
  const fp = (args.file_path || args.filePath) as string | undefined;
  if (!fp) return null;
  return classifyAgentPath(fp, root);
}

/**
 * What a title reads beyond the call's own args: the result's artifact, which
 * carries a direct tool's vendor names, the computer root its paths start
 * with, and the result's text, which a bot-message call reports its outcome in.
 */
export interface ToolTitleContext {
  artifact?: unknown;
  root?: string | null;
  result?: unknown;
}

/** The two tools a bot uses to write to another bot of its workspace. */
const BOT_MESSAGE_TOOLS = new Set(['send_bot_message', 'report_to']);

const BOT_MESSAGE_KINDS = new Set(['message', 'request', 'reply', 'report', 'question', 'notice']);

/** A tool result's text, whatever shape the transport handed it over in. */
function toolResultText(result: unknown): string {
  if (typeof result === 'string') return result;
  if (Array.isArray(result)) return result.map(toolResultText).filter(Boolean).join('\n');
  if (result && typeof result === 'object') {
    const content = (result as { content?: unknown }).content;
    if (content !== undefined) return toolResultText(content);
  }
  return '';
}

/** The bot a call addressed, from its args: both tools name it `to` when the
 *  model passes one (`report_to` names its requester only in its answer). */
function botMessageTarget(toolName: string, args: ToolCallArgs | undefined, result: string): string {
  const raw = args?.to ?? args?.assignee;
  if (typeof raw === 'string' && raw.trim()) return raw.trim();
  if (toolName !== 'report_to') return '';
  const match = /^reported to (.+?)(?: \(|$)/i.exec(result.trim());
  return match ? match[1].trim() : '';
}

/** The kind the reader is asked for, defaulting as the tool does. */
function botMessageKind(toolName: string, args: ToolCallArgs | undefined): string {
  if (toolName === 'report_to') return 'report';
  const kind = typeof args?.kind === 'string' ? args.kind.trim().toLowerCase() : 'message';
  return BOT_MESSAGE_KINDS.has(kind) ? kind : 'message';
}

/**
 * What the call's own answer says became of it. A refusal names the specific
 * reason when it can ("already", "failed", "missing"), and a report's own
 * delivery status rides in its trailing parenthetical: delivered/queued when
 * the report reached the requester, failed/missing/already when it did not.
 */
function botMessageStatus(toolName: string, result: string): string | null {
  const text = result.trim().toLowerCase();
  if (!text) return null;
  if (text.startsWith('refused')) {
    if (text.includes('already')) return 'already';
    if (text.includes('no assignment') || text.includes('no longer exists')) return 'missing';
    if (text.includes('outcome must be')) return 'failed';
    return 'refused';
  }
  if (text.startsWith('queued')) return 'queued';
  if (text.startsWith('delivered')) return 'delivered';
  if (toolName === 'report_to' && text.startsWith('reported')) {
    // "reported to Scout (delivered)" — the parenthetical is the delivery.
    const status = /\(([a-z]+)\)/.exec(text)?.[1];
    if (status === 'delivered' || status === 'queued' || status === 'failed'
      || status === 'missing' || status === 'already' || status === 'refused') {
      return status;
    }
    // "reported (no requester to notify)" / "(the requester bot is gone)":
    // the report closed the assignment but reached nobody.
    if (text.includes('no requester') || text.includes('requester bot is gone')
      || text.includes('missing')) return 'missing';
    // A report whose own message could not be sent says so after "reported".
    if (text.includes('refused')) return 'refused';
    return 'delivered';
  }
  return null;
}

interface BotMessageLabels {
  /** Present tense, while the call runs. */
  running: string;
  /** Past tense, once it settled. */
  title: string;
  /** What became of it, as the row's pill; null when the answer did not say. */
  summary: string | null;
}

/**
 * A bot-to-bot call in the words ds-bot's activity row uses: "Messaging Scout ·
 * request" while it runs, then "Messaged Scout" with what became of it. Null
 * for every other tool.
 */
function botMessageLabels(
  toolName: string,
  args: ToolCallArgs | undefined,
  t?: TFn,
  result?: unknown,
): BotMessageLabels | null {
  if (!BOT_MESSAGE_TOOLS.has(toolName)) return null;
  const raw = toolResultText(result);
  const name = botMessageTarget(toolName, args, raw);
  const kind = botMessageKind(toolName, args);
  const kindLabel = t ? t(`toolArtifact.botMessage.kind.${kind}`) : kind;
  // A report names its requester only in its answer, so while it runs it can
  // say what it is, not who to.
  const reporting = toolName === 'report_to' && !name;
  const running = reporting
    ? (t?.('toolArtifact.botMessage.reporting') ?? 'Reporting back · report')
    : name
      ? (t?.('toolArtifact.botMessage.messaging', { name, kind: kindLabel }) ?? `Messaging ${name} · ${kind}`)
      : (t?.('toolArtifact.botMessage.messagingBot', { kind: kindLabel }) ?? `Messaging another bot · ${kind}`);
  const title = toolName === 'report_to'
    ? (name
        ? (t?.('toolArtifact.botMessage.reported', { name }) ?? `Reported to ${name}`)
        : (t?.('toolArtifact.botMessage.reportedBack') ?? 'Reported back'))
    : (name
        ? (t?.('toolArtifact.botMessage.messaged', { name }) ?? `Messaged ${name}`)
        : (t?.('toolArtifact.botMessage.messagedBot') ?? 'Messaged another bot'));
  const status = botMessageStatus(toolName, raw);
  return {
    running,
    title,
    summary: status ? (t?.(`toolArtifact.botMessage.${status}`) ?? status) : null,
  };
}

export function getDisplayName(
  rawToolName: string,
  t?: TFn,
  args?: ToolCallArgs,
  { artifact, root }: ToolTitleContext = {},
): string {
  const info = classifyFromArgs(rawToolName, args, root);
  if (info) {
    if (info.kind === 'skill') {
      return t ? t('toolArtifact.tool.skill') : 'Skill';
    }
    if (info.kind === 'memory') {
      const isWorkspaceTier = info.tier === 'workspace';
      if (isWorkspaceTier) return t ? t('toolArtifact.tool.workspaceMemory') : 'Workspace Memory';
      return t ? t('toolArtifact.tool.memory') : 'Memory';
    }
    if (info.kind === 'memo') {
      return t ? t('toolArtifact.tool.memo') : 'Memo';
    }
    if (info.kind === 'user-data') {
      return t ? t(`toolArtifact.tool.${info.entity}`) : entityLabel(info.entity);
    }
  }
  const direct = directToolDisplayName(rawToolName, artifact);
  if (direct) return direct;
  const config = TOOL_DISPLAY_CONFIG[rawToolName];
  if (t && config?.i18nKey) return t(`toolArtifact.tool.${config.i18nKey}`);
  return config?.displayName || rawToolName;
}

/** Title-case fallback when no `t` is supplied (tests, server-rendered logs). */
function entityLabel(entity: UserDataEntity): string {
  if (entity === 'portfolio') return 'Portfolio';
  if (entity === 'watchlist') return 'Watchlist';
  if (entity === 'automations') return 'Automations';
  if (entity === 'user') return 'Account';
  return 'Preference';
}

/** A subagent spawn, under either spelling the stream has used for it. */
export function isTaskTool(toolName: string | undefined): boolean {
  return toolName === 'Task' || toolName === 'task';
}

export function getToolIcon(rawToolName: string, args?: ToolCallArgs, root?: string | null): LucideIcon {
  const info = classifyFromArgs(rawToolName, args, root);
  if (info) {
    if (info.kind === 'skill') return Sparkles;
    if (info.kind === 'memory') return BookMarked;
    if (info.kind === 'memo') {
      // Distinguish memo writes/edits from reads with a "book + plus" glyph
      // so the timeline row hints that the agent modified the memo (even
      // though current backend rules make this read-only by design).
      return FILE_WRITE_TOOLS.has(rawToolName) ? BookPlus : BookText;
    }
    // Automations take the glyph check_automations uses, so the file and the
    // tool read as one surface.
    if (info.kind === 'user-data') return info.entity === 'automations' ? Clock : User;
  }
  if (parseDirectToolName(rawToolName)) return Plug;
  return TOOL_DISPLAY_CONFIG[rawToolName]?.icon || Wrench;
}

export function getInProgressText(rawToolName: string, toolCall: ToolCall | undefined, t?: TFn, root?: string | null): string {
  const args = toolCall?.args;
  const tr = t
    ? (key: string, opts?: Record<string, unknown>) =>
        opts === undefined ? t(`toolArtifact.inProgress.${key}`) : t(`toolArtifact.inProgress.${key}`, opts)
    : null;

  // Path-aware variants for store-backed paths. These short-circuit the
  // generic Read/Write/Edit branches below.
  const info = classifyFromArgs(rawToolName, args, root);
  if (info) {
    if (info.kind === 'skill' && rawToolName === 'Read') {
      return info.name
        ? (tr?.('activatingSkillName', { name: info.name }) ?? `activating skill ${info.name}...`)
        : (tr?.('activatingSkill') ?? 'activating skill...');
    }
    if (info.kind === 'memory') {
      const topic = topicFromMemoryKey(info.key);
      const ws = info.tier === 'workspace';
      if (rawToolName === 'Read') {
        if (info.isIndex) {
          return ws
            ? (tr?.('readingWorkspaceMemory') ?? 'reading workspace memory...')
            : (tr?.('readingMemory') ?? 'reading memory...');
        }
        return ws
          ? (tr?.('readingWorkspaceMemoryTopic', { topic }) ?? `reading workspace memory about ${topic}...`)
          : (tr?.('readingMemoryTopic', { topic }) ?? `reading memory about ${topic}...`);
      }
      if (rawToolName === 'Write') {
        // Index writes shouldn't render the topic — `topicFromMemoryKey('memory.md')`
        // returns 'memory', which would print "adding memory memory...".
        if (info.isIndex) {
          return ws
            ? (tr?.('addingWorkspaceMemory') ?? 'adding workspace memory...')
            : (tr?.('addingMemory') ?? 'adding memory...');
        }
        return ws
          ? (tr?.('addingWorkspaceMemoryTopic', { topic }) ?? `adding workspace memory ${topic}...`)
          : (tr?.('addingMemoryTopic', { topic }) ?? `adding memory ${topic}...`);
      }
      if (rawToolName === 'Edit') {
        if (info.isIndex) {
          return ws
            ? (tr?.('updatingWorkspaceMemory') ?? 'updating workspace memory...')
            : (tr?.('updatingMemory') ?? 'updating memory...');
        }
        return ws
          ? (tr?.('updatingWorkspaceMemoryTopic', { topic }) ?? `updating workspace memory ${topic}...`)
          : (tr?.('updatingMemoryTopic', { topic }) ?? `updating memory ${topic}...`);
      }
    }
    if (info.kind === 'memo') {
      if (rawToolName === 'Read') {
        if (info.isIndex) {
          return tr?.('readingMemoIndex') ?? 'reading memo index...';
        }
        return tr?.('readingMemoSlug', { slug: info.key }) ?? `reading memo ${info.key}...`;
      }
      if (rawToolName === 'Write') {
        return tr?.('writingMemoSlug', { slug: info.key }) ?? `writing memo ${info.key}...`;
      }
      if (rawToolName === 'Edit') {
        return tr?.('updatingMemoSlug', { slug: info.key }) ?? `updating memo ${info.key}...`;
      }
    }
    if (info.kind === 'user-data') {
      const { entity } = info;
      // Write and Edit both surface as "updating": UserDataBackend and
      // AutomationsBackend apply either as changes to the canonical DB rows,
      // so the user-facing verb is the same.
      if (rawToolName === 'Read') {
        return tr?.(`reading_${entity}`) ?? `reading ${entity}...`;
      }
      return tr?.(`updating_${entity}`) ?? `updating ${entity}...`;
    }
  }

  const direct = parseDirectToolName(rawToolName);
  if (direct) {
    return direct.server
      ? (tr?.('callingServer', { server: direct.server }) ?? `calling ${direct.server}...`)
      : (tr?.('processing') ?? 'processing...');
  }

  switch (rawToolName) {
    case 'get_daily_prices':
    case 'get_stock_daily_prices':
      return args?.symbol
        ? (tr?.('fetchingSymbolPrices', { symbol: args.symbol }) ?? `fetching ${args.symbol} prices...`)
        : (tr?.('fetchingPrices') ?? 'fetching prices...');
    case 'get_company_overview':
      return args?.symbol
        ? (tr?.('analyzingSymbol', { symbol: args.symbol }) ?? `analyzing ${args.symbol}...`)
        : (tr?.('analyzing') ?? 'analyzing...');
    case 'get_quote': {
      const symbols = Array.isArray(args?.symbols)
        ? (args.symbols as unknown[]).filter((s): s is string => typeof s === 'string').join(', ')
        : '';
      return symbols
        ? (tr?.('fetchingSymbolQuotes', { symbols }) ?? `quoting ${symbols}...`)
        : (tr?.('fetchingQuotes') ?? 'fetching quotes...');
    }
    case 'get_market_overview':
      return tr?.('fetchingMarketOverview') ?? 'fetching market overview...';
    case 'get_market_indices':
      return tr?.('fetchingMarketIndices') ?? 'fetching market indices...';
    case 'get_sector_performance':
      return tr?.('fetchingSectorData') ?? 'fetching sector data...';
    case 'screen_stocks':
      return tr?.('screeningStocks') ?? 'screening stocks...';
    case 'get_options_chain':
      return args?.underlying
        ? (tr?.('fetchingSymbolOptions', { symbol: args.underlying }) ?? `fetching ${args.underlying} options...`)
        : (tr?.('fetchingOptions') ?? 'fetching options...');
    case 'get_market_movers':
      if (args?.direction === 'losers') return tr?.('fetchingLosers') ?? 'fetching top losers...';
      return tr?.('fetchingGainers') ?? 'fetching top gainers...';
    case 'watch_market': {
      if (args?.action === 'unwatch') return tr?.('unwatchingMarket') ?? 'stopping market watch...';
      if (args?.action === 'cancel') return tr?.('cancellingPriceTargets') ?? 'cancelling price targets...';
      // Targets stand apart from the watch, so a call that sets only targets
      // starts no watch, and one with neither only reads the state.
      const has = (key: string) => { const v = args?.[key]; return Array.isArray(v) && v.length > 0; };
      if (has('symbols')) return tr?.('watchingMarket') ?? 'starting market watch...';
      if (has('targets')) return tr?.('settingPriceTargets') ?? 'setting price targets...';
      return tr?.('checkingMarketWatch') ?? 'checking market watch...';
    }
    case 'schedule_wakeup': {
      const tw = (key: string, fallback: string) => (t ? t(`chat.wakeups.${key}`) : fallback);
      if (quietArg(args)) return tw('endingQuietly', 'ending the check...');
      if (wakeupArgListed(args, 'triggers')) return tw('settingWakeups', 'setting wakeups...');
      if (wakeupArgListed(args, 'cancel')) return tw('cancellingWakeups', 'cancelling wakeups...');
      return tw('checkingWakeups', 'checking wakeups...');
    }
    case 'list_bots':
      return tr?.('listingBots') ?? 'listing bots...';
    case 'create_bot':
      return args?.name
        ? (tr?.('creatingName', { name: args.name }) ?? `creating ${args.name}...`)
        : (tr?.('creatingBot') ?? 'creating bot...');
    case 'delegate_to_analyst':
      return args?.bot
        ? (tr?.('delegatingTo', { bot: args.bot }) ?? `delegating to ${args.bot}...`)
        : (tr?.('delegating') ?? 'delegating...');
    case 'thread_status':
      return tr?.('checkingThreadStatus') ?? 'checking what is running...';
    case 'update_plan':
      return tr?.('updatingPlan') ?? 'updating plan...';
    case 'publish_artifact':
      return tr?.('publishingArtifact') ?? 'publishing artifact...';
    case 'list_knowledge_notes':
      return tr?.('listingKnowledgeNotes') ?? 'listing knowledge notes...';
    case 'read_knowledge_note':
      return tr?.('readingKnowledgeNote') ?? 'reading knowledge note...';
    case 'write_knowledge_note':
      return tr?.('writingKnowledgeNote') ?? 'writing knowledge note...';
    case 'search_knowledge_base':
      return tr?.('searchingKnowledgeBase') ?? 'searching knowledge base...';
    case 'list_rooms':
      return tr?.('listingRooms') ?? 'listing rooms...';
    case 'read_room':
      return tr?.('readingRoom') ?? 'reading room...';
    case 'post_to_room':
      return tr?.('postingToRoom') ?? 'posting to room...';
    case 'get_sec_filing':
      return args?.symbol
        ? (tr?.('fetchingSymbolFiling', { symbol: args.symbol }) ?? `fetching ${args.symbol} filing...`)
        : (tr?.('fetchingFiling') ?? 'fetching filing...');
    case 'Glob': {
      const pattern = args?.pattern;
      return pattern
        ? (tr?.('searchingPattern', { pattern }) ?? `searching '${pattern}'...`)
        : (tr?.('searching') ?? 'searching...');
    }
    case 'Grep': {
      const pattern = args?.pattern;
      return pattern
        ? (tr?.('searchingForPattern', { pattern }) ?? `searching for '${pattern}'...`)
        : (tr?.('searching') ?? 'searching...');
    }
    case 'WebSearch': {
      const query = args?.query;
      return query
        ? (tr?.('searchingQuery', { query }) ?? `searching '${query}'...`)
        : (tr?.('searching') ?? 'searching...');
    }
    case 'WebFetch': {
      try {
        const domain = args?.url ? new URL(args.url).hostname : null;
        return domain
          ? (tr?.('fetchingDomain', { domain }) ?? `fetching ${domain}...`)
          : (tr?.('fetching') ?? 'fetching...');
      } catch {
        return tr?.('fetching') ?? 'fetching...';
      }
    }
    case 'Write': {
      const fp = args?.file_path || args?.filePath || '';
      const name = fp.split('/').pop();
      return name
        ? (tr?.('writingFile', { name }) ?? `writing ${name}...`)
        : (tr?.('writing') ?? 'writing...');
    }
    case 'Read': {
      const fp = args?.file_path || args?.filePath || '';
      const name = fp.split('/').pop();
      return name
        ? (tr?.('readingFile', { name }) ?? `reading ${name}...`)
        : (tr?.('reading') ?? 'reading...');
    }
    case 'Edit': {
      const fp = args?.file_path || args?.filePath || '';
      const name = fp.split('/').pop();
      return name
        ? (tr?.('editingFile', { name }) ?? `editing ${name}...`)
        : (tr?.('editing') ?? 'editing...');
    }
    case 'Bash':
      return args?.description ? `${args.description}...` : (tr?.('runningCommand') ?? 'running command...');
    case 'ExecuteCode':
      return args?.description ? `${args.description}...` : (tr?.('executing') ?? 'executing...');
    case 'TaskOutput':
      return args?.timeout
        ? (tr?.('waitingForSubagent') ?? 'waiting for subagent...')
        : (tr?.('fetchingTaskOutput') ?? 'fetching task output...');
    case 'check_automations':
      return tr?.('checkingAutomations') ?? 'checking automations...';
    case 'ThreadStatus':
      return tr?.('checkingThreadStatus') ?? 'checking what is running...';
    case 'create_automation':
      return args?.name
        ? (tr?.('creatingName', { name: args.name }) ?? `creating ${args.name}...`)
        : (tr?.('creatingAutomation') ?? 'creating automation...');
    case 'manage_automation':
      return args?.action
        ? (tr?.('actionAutomation', { action: args.action }) ?? `${args.action} automation...`)
        : (tr?.('managingAutomation') ?? 'managing automation...');
    case 'draw_chart_annotation':
      return tr?.('annotatingChart') ?? 'annotating chart...';
    case 'manage_chart_annotations':
      return tr?.('updatingAnnotations') ?? 'updating annotations...';
    case 'send_message': {
      const app = messagingAppName(platformOf(args?.target));
      return app
        ? (tr?.('sendingTo', { app }) ?? `sending to ${app}...`)
        : (tr?.('sendingMessage') ?? 'sending message...');
    }
    case 'list_message_targets':
      return tr?.('listingMessageTargets') ?? 'listing message targets...';
    // Both spellings of each, so a replayed historical thread reads the same
    // as a turn that just made the call.
    case 'show_widget':
    case 'ShowWidget':
      return args?.title
        ? (tr?.('renderingWidgetName', { name: args.title }) ?? `rendering ${args.title}...`)
        : (tr?.('renderingWidget') ?? 'rendering widget...');
    case 'get_preview_url':
    case 'GetPreviewUrl':
      return args?.title
        ? (tr?.('startingPreviewName', { name: args.title }) ?? `starting ${args.title}...`)
        : (tr?.('startingPreview') ?? 'starting preview...');
    default:
      return tr?.('processing') ?? 'processing...';
  }
}

/** One readable line of a tool result, capped so a pill stays a pill. */
function firstResultLine(text: string): string | null {
  for (const line of text.split('\n')) {
    const trimmed = line.trim();
    if (!trimmed) continue;
    // The market tools' summary opens with a markdown header block; the data
    // line is what a one-line preview should name.
    if (trimmed.startsWith('#')) continue;
    if (trimmed.startsWith('数据时间') || trimmed.startsWith('时间轴') || trimmed.startsWith('区间：')) continue;
    return trimmed.length > 160 ? `${trimmed.slice(0, 157)}…` : trimmed;
  }
  return null;
}

/**
 * A market tool's answer as one line.
 *
 * The tools return `{"summary": "…", "artifact": {…}}`; the wire preview is
 * normally the summary's first data line already, but a full JSON body (or one
 * that survived a round-trip) should still render its summary rather than the
 * raw envelope. A preview cut mid-JSON falls back to its own first line.
 */
function marketResultSummary(toolName: string, result: unknown): string | null {
  if (!MARKET_SUMMARY_TOOLS.has(toolName)) return null;
  const text = toolResultText(result).trim();
  if (!text) return null;
  if (text.startsWith('{')) {
    try {
      const parsed = JSON.parse(text) as { summary?: unknown };
      if (typeof parsed.summary === 'string') return firstResultLine(parsed.summary);
    } catch {
      // A preview may stop before the JSON closes; read it as text below.
    }
  }
  return firstResultLine(text);
}

/** The tools whose `preview` is the answer's own prose, usable as a pill. */
const PROSE_RESULT_TOOLS = new Set([
  'list_bots', 'create_bot', 'delegate_to_analyst', 'update_plan',
]);

/** The market tools whose result is a summary line, not an object to name. */
const MARKET_SUMMARY_TOOLS = new Set([
  'get_quote', 'get_daily_prices', 'get_stock_daily_prices', 'get_market_overview',
]);

/** The file name a path ends in, for a pill. */
function lastSegment(path: unknown): string | null {
  if (typeof path !== 'string' || !path.trim()) return null;
  return path.trim().split('/').filter(Boolean).pop() || null;
}

/**
 * The meaningful object a settled row names as its pill (a topic, slug, skill
 * name, or what became of a bot message). `result` is the call's own answer,
 * which a bot-message call reports its outcome in; every other summary comes
 * from the args, and `t` localizes the bot-message pill.
 */
export function getCompletedSummary(
  toolName: string,
  toolCall: ToolCall | undefined,
  t?: TFn,
  root?: string | null,
  result?: unknown,
): string | null {
  const args = toolCall?.args;
  const botTalk = botMessageLabels(toolName, args, t, result);
  if (botTalk) return botTalk.summary;
  // Market tools answer with a text summary beside the machine-readable
  // artifact; the summary is the line a reader wants, not the envelope.
  const market = marketResultSummary(toolName, result);
  if (market) return market;
  // Bot-directory / plan tools answer in prose ("3 个 Bot：…", "计划已更新…").
  if (PROSE_RESULT_TOOLS.has(toolName)) {
    const prose = firstResultLine(toolResultText(result));
    if (prose) return prose;
  }
  if (!args) return null;
  // Path-aware summaries: emit just the meaningful object (skill name, topic,
  // memo slug). The verb is carried by getDisplayName / row label.
  const info = classifyFromArgs(toolName, args, root);
  if (info) {
    if (info.kind === 'skill') return info.name || null;
    if (info.kind === 'memory') {
      // Index files: no pill — the row title already says "Read memory" /
      // "Added memory" etc., and the row itself becomes the click target.
      if (info.isIndex) return null;
      return topicFromMemoryKey(info.key) || null;
    }
    if (info.kind === 'memo') {
      if (info.isIndex) return null;
      return info.key || null;
    }
    if (info.kind === 'user-data') {
      // A profile row's title already names its file ("Read portfolio").
      // Automations are one file each, so the pill says which one.
      if (info.entity !== 'automations') return null;
      return info.rawPath.split('/').pop()?.replace(/\.json$/, '') || null;
    }
  }
  // Annotation steps: headline reads "NVDA · 1D" — the chart instance the draw
  // targets. `timeframe` defaults to 1day server-side, so a missing arg means 1D.
  // INTERVAL_LABEL is the shared chart interval→label map (chartConstants).
  if (toolName === 'draw_chart_annotation' || toolName === 'manage_chart_annotations') {
    if (!args.symbol) return null;
    const tf = (args.timeframe as string) || '1day';
    return `${String(args.symbol).toUpperCase()} · ${INTERVAL_LABEL[tf] ?? tf}`;
  }
  // The workspace file an artifact or note call names, and the room a post
  // went to: the object the row is about, not the tool's verb.
  if (toolName === 'publish_artifact') return args.name || lastSegment(args.path);
  // Neither deliverable is a file: a widget is named by its own title, and an
  // app by its title, else by the port it serves on.
  if (toolName === 'show_widget' || toolName === 'ShowWidget') return args.title || null;
  if (toolName === 'get_preview_url' || toolName === 'GetPreviewUrl') {
    // The app's own label, else where it serves: the port is the identity the
    // panel opens it by, and the path is the page on it.
    if (args.title) return args.title;
    const port = typeof args.port === 'number' ? args.port : null;
    // A rooted path is the page on the port; a bare one is named by its last
    // segment (the way every other path pill names one). Either way it reads as
    // `/page` after the port, never as `:8050page`.
    const rawPath = typeof args.path === 'string' ? args.path : undefined;
    const named = rawPath?.startsWith('/') ? rawPath : lastSegment(rawPath);
    const path = named && !named.startsWith('/') ? `/${named}` : named;
    if (port === null) return path;
    return path ? `:${port}${path}` : `:${port}`;
  }
  if (toolName === 'read_knowledge_note' || toolName === 'write_knowledge_note') return lastSegment(args.path);
  if (toolName === 'read_room') return args.room_id ?? null;
  if (toolName === 'post_to_room') return firstResultLine(args.content ?? '');
  if (toolName === 'schedule_wakeup') return args.when ?? null;
  // Direct MCP tools: the collapsed line masks account ids; the detail view does not.
  if (parseDirectToolName(toolName)) return summarizeDirectToolArgs(args);
  // The app a send was addressed to. With no target it went to the turn's own
  // conversation, which the call alone does not name.
  if (toolName === 'send_message') return messagingAppName(platformOf(args.target));
  if (args.description) return args.description;
  if (args.symbol) return args.symbol;
  if (args.query) return args.query;
  if (args.pattern) return args.pattern;
  if (args.url) {
    try {
      return new URL(args.url).hostname;
    } catch {
      return args.url;
    }
  }
  if (args.file_path || args.filePath) {
    const fp = args.file_path || args.filePath;
    return fp!.split('/').pop() || null;
  }
  if (args.path) return lastSegment(args.path);
  return null;
}

/**
 * Full live-row label for the Active state. For path-aware tools this is a
 * single coherent phrase ("Reading memory about <topic>") with no leading
 * noun; for generic tools we fall back to the historic
 * `${displayName} ${progressText}` concat.
 */
export function getActiveLabel(toolName: string, toolCall: ToolCall | undefined, t?: TFn, root?: string | null): string {
  const args = toolCall?.args;
  const botTalk = botMessageLabels(toolName, args, t);
  if (botTalk) return botTalk.running;
  const info = classifyFromArgs(toolName, args, root);
  if (info && info.kind !== 'file') {
    // getInProgressText already produces the full phrase for path-aware paths.
    return getInProgressText(toolName, toolCall, t, root);
  }
  const dn = getDisplayName(toolName, t, args, { root });
  const pt = getInProgressText(toolName, toolCall, t, root);
  return pt ? `${dn} ${pt}` : dn;
}

/**
 * Title for completed timeline rows. Returns the past-tense verb phrase for
 * path-aware tools ("Read memory", "Added memory", "Activated skill") and the
 * generic displayName otherwise.
 *
 * The result's artifact is optional because a row is only completed once, and
 * a direct tool's vendor names ride on it: without it the title falls back to
 * parsing the model-facing name, which is lossy for an aliased one.
 */
export function getCompletedRowTitle(
  toolName: string,
  toolCall: ToolCall | undefined,
  t?: TFn,
  context: ToolTitleContext = {},
): string {
  const args = toolCall?.args;
  const botTalk = botMessageLabels(toolName, args, t, context.result);
  if (botTalk) return botTalk.title;
  const info = classifyFromArgs(toolName, args, context.root);
  if (info) {
    if (info.kind === 'skill' && toolName === 'Read') {
      return t ? t('toolArtifact.completed.activatedSkill') : 'Activated skill';
    }
    if (info.kind === 'memory') {
      const ws = info.tier === 'workspace';
      if (toolName === 'Write') {
        return t ? t('toolArtifact.completed.addedMemory') : 'Added memory';
      }
      if (toolName === 'Edit') {
        return t ? t('toolArtifact.completed.updatedMemory') : 'Updated memory';
      }
      if (toolName === 'Read') {
        if (ws) return t ? t('toolArtifact.completed.readWorkspaceMemory') : 'Read workspace memory';
        return t ? t('toolArtifact.completed.readMemory') : 'Read memory';
      }
    }
    if (info.kind === 'memo') {
      if (toolName === 'Read') {
        if (info.isIndex) return t ? t('toolArtifact.completed.readMemoIndex') : 'Read memo index';
        return t ? t('toolArtifact.completed.readMemo') : 'Read memo';
      }
      // Distinguish Write vs Edit verbs so a regression that lets the agent
      // mutate a memo surfaces with the correct framing instead of "Read memo".
      if (toolName === 'Write') {
        return t ? t('toolArtifact.completed.wroteMemo') : 'Wrote memo';
      }
      if (toolName === 'Edit') {
        return t ? t('toolArtifact.completed.updatedMemo') : 'Updated memo';
      }
    }
    if (info.kind === 'user-data') {
      const { entity } = info;
      if (toolName === 'Read') {
        return t ? t(`toolArtifact.completed.read_${entity}`) : `Read ${entity}`;
      }
      return t ? t(`toolArtifact.completed.updated_${entity}`) : `Updated ${entity}`;
    }
  }
  return getDisplayName(toolName, t, args, context);
}

/**
 * Discriminator used by the content-aware accordion header. Maps a completed
 * tool call to a coarse category for counting. Memory is split into read vs
 * write so the header can collapse a mixed sequence into a single fragment
 * whose verb reflects whether anything was modified.
 */
export type ToolCategory =
  | 'skill'
  | 'memoryRead'
  | 'memoryWrite'
  | 'memo'        // Read on a memo path
  | 'memoWrite'   // Write/Edit/Save on a memo path (rare — backend currently
                  // restricts agents to read-only memo access — but we
                  // surface modifications distinctly so any future regression
                  // is visible to the user instead of being hidden behind the
                  // generic "read N memos" framing.)
  | 'profileRead'   // Read on .agents/user/profile/{user,portfolio,watchlist,preference}.json
  | 'profileWrite'  // Write/Edit on the same paths
  | 'automationsRead'   // Read on an automation's file in .agents/user/automations/
  | 'automationsWrite'  // Write/Edit on the same paths
  | 'code'
  | 'web'
  | 'search'      // Glob, Grep
  | 'fileRead'    // Read on a non-store path
  | 'fileEdit'    // Write/Edit/Save on a non-store path
  | 'generic';    // anything else (TaskOutput, MCP tools without artifacts, ...)

export function categorizeTool(toolName: string, toolCall: ToolCall | undefined, root?: string | null): ToolCategory {
  const args = toolCall?.args;
  const info = classifyFromArgs(toolName, args, root);
  if (info) {
    if (info.kind === 'skill') return 'skill';
    if (info.kind === 'memory') {
      return FILE_WRITE_TOOLS.has(toolName) ? 'memoryWrite' : 'memoryRead';
    }
    if (info.kind === 'memo') {
      return FILE_WRITE_TOOLS.has(toolName) ? 'memoWrite' : 'memo';
    }
    if (info.kind === 'user-data') {
      const write = FILE_WRITE_TOOLS.has(toolName);
      if (info.entity === 'automations') return write ? 'automationsWrite' : 'automationsRead';
      return write ? 'profileWrite' : 'profileRead';
    }
    // info.kind === 'file' (a known file tool but path is generic) falls
    // through to the per-tool bucketing below.
  }
  if (toolName === 'ExecuteCode' || toolName === 'Bash') return 'code';
  if (toolName === 'WebSearch' || toolName === 'WebFetch') return 'web';
  if (toolName === 'Glob' || toolName === 'Grep') return 'search';
  if (FILE_READ_TOOLS.has(toolName)) return 'fileRead';
  if (FILE_WRITE_TOOLS.has(toolName)) return 'fileEdit';
  return 'generic';
}

function formatByteSize(bytes: number, t?: TFn): string | null {
  if (bytes < 100) return null;
  if (bytes < 1000) {
    return t ? t('toolArtifact.nChars', { count: bytes }) : `~${bytes} chars`;
  }
  const size = (bytes / 1000).toFixed(1);
  return t ? t('toolArtifact.nKB', { size }) : `~${size} KB`;
}

export function getPreparingText(toolName: string, argsLength: number, t?: TFn): string {
  const size = formatByteSize(argsLength, t);
  const sizeLabel = size ? ` (${size})` : '';
  const tr = t
    ? (key: string, opts?: Record<string, unknown>) =>
        opts === undefined ? t(`toolArtifact.preparing.${key}`) : t(`toolArtifact.preparing.${key}`, opts)
    : null;

  switch (toolName) {
    case 'Write':
      return tr?.('writingCode', { size: sizeLabel }) ?? `writing code${sizeLabel}...`;
    case 'Edit':
      return tr?.('composingEdits', { size: sizeLabel }) ?? `composing edits${sizeLabel}...`;
    case 'Bash':
      return tr?.('preparingCommand', { size: sizeLabel }) ?? `preparing command${sizeLabel}...`;
    case 'ExecuteCode':
      return tr?.('composingCode', { size: sizeLabel }) ?? `composing code${sizeLabel}...`;
    case 'WebSearch':
      return tr?.('craftingSearch') ?? 'crafting search...';
    case 'WebFetch':
      return tr?.('preparingRequest') ?? 'preparing request...';
    case 'Grep':
      return tr?.('buildingSearchPattern') ?? 'building search pattern...';
    case 'send_message':
      return tr?.('composingMessage', { size: sizeLabel }) ?? `composing message${sizeLabel}...`;
    case 'list_message_targets':
      return tr?.('preparingRequest') ?? 'preparing request...';
    default:
      return tr?.('generating', { size: sizeLabel }) ?? `generating${sizeLabel}...`;
  }
}

/**
 * Detects if a tool result was truncated due to size and saved to filesystem.
 * Returns { isTruncated, filePath, preview } or { isTruncated: false }.
 */
export function parseTruncatedResult(content: string | null | undefined): ParseTruncatedResult {
  if (!content || typeof content !== 'string') return { isTruncated: false };

  if (!content.startsWith('Tool result too large')) return { isTruncated: false };

  // Extract the filesystem path
  const prefix = LARGE_TOOL_RESULTS_PREFIX.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const pathMatch = content.match(new RegExp(`saved in the filesystem at this path:\\s*(${prefix}\\S+)`));
  const filePath = pathMatch?.[1] || null;

  // Extract the preview (everything after the "head and tail" intro line)
  const previewMatch = content.match(/indicate omitted lines in the middle of the content\):\n\n([\s\S]*)$/);
  const rawPreview = previewMatch?.[1]?.trim() || '';

  return { isTruncated: true, filePath, preview: rawPreview };
}

/**
 * Strips `cat -n` style line number prefixes from content.
 * Matches lines like "     1\t..." or "  123\t..." and removes the prefix.
 * Only strips if the majority of lines match the pattern (to avoid false positives).
 */
export function stripLineNumbers(content: string | null | undefined): string | null | undefined {
  if (!content || typeof content !== 'string') return content;

  const lines = content.split('\n');
  // Check if content has line number prefixes: spaces + digits + tab
  const lineNumPattern = /^\s*\d+\t/;
  const matchCount = lines.filter((l) => lineNumPattern.test(l)).length;

  // Only strip if >50% of non-empty lines match the pattern
  const nonEmptyLines = lines.filter((l) => l.trim().length > 0).length;
  if (nonEmptyLines === 0 || matchCount / nonEmptyLines < 0.5) return content;

  return lines
    .map((line) => line.replace(lineNumPattern, ''))
    .join('\n');
}
