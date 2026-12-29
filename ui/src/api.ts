import type {
  ConfigData,
  ConfigResponse,
  ExternalScanReport,
  ExternalSessionPreview,
  ExternalSourceKind,
  GatewayProbeResult,
  HandbooksResponse,
  ListMemoriesParams,
  ListMemoriesResponse,
  MemoryDetail,
  MutateHandbookParams,
  MutateHandbookResponse,
  MutateMemoryParams,
  MutateMemoryResponse,
  OpenDashboardPayload,
  OpsStatus,
  OverviewData,
  RestartServerResult,
  RolloutDetail,
  ScanExternalSessionsParams,
  TriggerConsolidateResult,
  TriggerExternalImportParams,
  UpdateApplyResult,
  UpdateChannel,
  UpdateCheckResult,
} from './types';

const PROTOCOL_VERSION = '2026-01-26';
const DEFAULT_REQUEST_TIMEOUT_MS = 60_000;
const FALLBACK_NO_INPUT_MS = 220;
const FALLBACK_AFTER_INPUT_MS = 450;

type CallToolResultLike = {
  content?: Array<{ type?: string; text?: string }>;
  structuredContent?: unknown;
  isError?: boolean;
};

type HostContextLike = {
  theme?: 'light' | 'dark';
  styles?: {
    variables?: Record<string, string | undefined>;
  };
};

type PendingRequest = {
  resolve: (value: unknown) => void;
  reject: (reason: Error) => void;
  timer: number;
};

function applyDocumentTheme(theme: 'light' | 'dark'): void {
  const root = document.documentElement;
  root.setAttribute('data-theme', theme);
  root.style.colorScheme = theme;
}

function applyHostStyleVariables(variables: Record<string, string | undefined>): void {
  const root = document.documentElement;
  for (const [key, value] of Object.entries(variables)) {
    if (value !== undefined) {
      root.style.setProperty(key, value);
    }
  }
}

function extractTextContent(result: CallToolResultLike): string {
  if (!Array.isArray(result.content)) return '';
  return result.content
    .filter((c) => c && c.type === 'text' && typeof c.text === 'string')
    .map((c) => c.text as string)
    .join('\n')
    .trim();
}

function unwrapToolResult<T>(result: CallToolResultLike, toolName: string): T {
  if (result.isError) {
    const errText = extractTextContent(result) || `工具 ${toolName} 执行失败`;
    throw new Error(errText);
  }
  if (result.structuredContent !== undefined && result.structuredContent !== null) {
    return result.structuredContent as T;
  }
  const text = extractTextContent(result);
  if (text) {
    try {
      return JSON.parse(text) as T;
    } catch {
      // fall through
    }
  }
  throw new Error(`工具 ${toolName} 未返回有效的 structuredContent`);
}

function isOverviewData(val: unknown): val is OverviewData {
  return (
    typeof val === 'object' &&
    val !== null &&
    'active_memories' in val &&
    'summaries' in val
  );
}

function isListMemoriesResponse(val: unknown): val is ListMemoriesResponse {
  return (
    typeof val === 'object' &&
    val !== null &&
    'items' in val &&
    Array.isArray((val as { items?: unknown }).items) &&
    'total' in val
  );
}

function isOpsStatus(val: unknown): val is OpsStatus {
  return (
    typeof val === 'object' &&
    val !== null &&
    'backlog_global' in val &&
    'phase1_backend' in val &&
    Array.isArray((val as { failed_sessions?: unknown }).failed_sessions)
  );
}

export interface BridgeHandlers {
  onToolInput?: () => void;
  onInitialOverview: (
    overview: OverviewData,
    initialMemories?: ListMemoriesResponse,
    initialOps?: OpsStatus,
    fromLateToolResult?: boolean,
  ) => void;
  onFallbackLoad: () => void;
  onConnectError?: (err: Error) => void;
}

/**
 * Lightweight, zero-dependency SEP-1865 MCP Apps postMessage bridge.
 * Avoids bundling zod/v4, @modelcontextprotocol/client, jose, and
 * eventsource-parser (~225 KB minified) plus ResizeObserver layout thrashing
 * into the single-file HTML that Antigravity re-fetches on every view open.
 */
export class MemoryApiBridge {
  private nextId = 1;
  private pending = new Map<number | string, PendingRequest>();
  private hostContext: HostContextLike = {};
  private initialResultReceived = false;
  private toolInputReceived = false;
  private fallbackTriggered = false;
  private connected = false;
  private messageListener: ((event: MessageEvent) => void) | null = null;
  private fallbackTimer: number | null = null;

  private applyHostTheme(
    theme?: 'light' | 'dark',
    variables?: Record<string, string | undefined>,
  ): void {
    if (theme) {
      applyDocumentTheme(theme);
    }
    if (variables) {
      applyHostStyleVariables(variables);
    }
  }

  private post(message: Record<string, unknown>): void {
    window.parent.postMessage(message, '*');
  }

  private sendRequest(
    method: string,
    params: Record<string, unknown>,
    timeoutMs = DEFAULT_REQUEST_TIMEOUT_MS,
  ): Promise<unknown> {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      const timer = window.setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`MCP 请求超时 (${method})`));
      }, timeoutMs);
      this.pending.set(id, { resolve, reject, timer });
      this.post({ jsonrpc: '2.0', id, method, params });
    });
  }

  private clearFallbackTimer(): void {
    if (this.fallbackTimer !== null) {
      window.clearTimeout(this.fallbackTimer);
      this.fallbackTimer = null;
    }
  }

  private scheduleFallback(delayMs: number, handlers: BridgeHandlers): void {
    if (this.initialResultReceived || this.fallbackTriggered) return;
    this.clearFallbackTimer();
    this.fallbackTimer = window.setTimeout(() => {
      this.fallbackTimer = null;
      if (!this.initialResultReceived && !this.fallbackTriggered) {
        this.fallbackTriggered = true;
        handlers.onFallbackLoad();
      }
    }, delayMs);
  }

  private deliverInitialPayload(
    payload: OpenDashboardPayload | OverviewData,
    handlers: BridgeHandlers,
  ): boolean {
    if (typeof payload === 'object' && payload !== null && 'overview' in payload && isOverviewData(payload.overview)) {
      this.initialResultReceived = true;
      this.clearFallbackTimer();
      const initialMemories = isListMemoriesResponse(payload.initial_memories)
        ? payload.initial_memories
        : undefined;
      const initialOps = isOpsStatus(payload.ops) ? payload.ops : undefined;
      handlers.onInitialOverview(payload.overview, initialMemories, initialOps, this.fallbackTriggered);
      return true;
    }
    if (isOverviewData(payload)) {
      this.initialResultReceived = true;
      this.clearFallbackTimer();
      handlers.onInitialOverview(payload, undefined, undefined, this.fallbackTriggered);
      return true;
    }
    return false;
  }

  async connect(handlers: BridgeHandlers): Promise<void> {
    if (this.messageListener) {
      window.removeEventListener('message', this.messageListener);
    }

    // Register listener BEFORE sending ui/initialize so no host notification is missed.
    this.messageListener = (event: MessageEvent) => {
      if (event.source !== window.parent) return;
      const data = event.data;
      if (!data || typeof data !== 'object' || data.jsonrpc !== '2.0') return;

      // JSON-RPC response to an outgoing request
      if (data.id !== undefined && !('method' in data)) {
        const entry = this.pending.get(data.id as number | string);
        if (!entry) return;
        this.pending.delete(data.id as number | string);
        window.clearTimeout(entry.timer);
        if (data.error && typeof data.error === 'object') {
          const msg =
            typeof data.error.message === 'string' && data.error.message
              ? data.error.message
              : `JSON-RPC error ${String(data.error.code ?? '')}`;
          entry.reject(new Error(msg));
        } else {
          entry.resolve(data.result);
        }
        return;
      }

      const method = typeof data.method === 'string' ? data.method : '';
      if (!method) return;

      // Incoming JSON-RPC request from host
      if (data.id !== undefined) {
        if (method === 'ping') {
          this.post({ jsonrpc: '2.0', id: data.id, result: {} });
        } else {
          this.post({
            jsonrpc: '2.0',
            id: data.id,
            error: { code: -32601, message: `Method not found: ${method}` },
          });
        }
        return;
      }

      // Incoming JSON-RPC notifications from host
      const params = (data.params && typeof data.params === 'object' ? data.params : {}) as Record<string, unknown>;
      switch (method) {
        case 'ui/notifications/tool-input': {
          this.toolInputReceived = true;
          handlers.onToolInput?.();
          if (this.connected) {
            this.scheduleFallback(FALLBACK_AFTER_INPUT_MS, handlers);
          }
          break;
        }
        case 'ui/notifications/tool-result': {
          const res = params as CallToolResultLike;
          if (res.isError) {
            this.clearFallbackTimer();
            const msg = extractTextContent(res) || '初始化工具执行失败';
            handlers.onConnectError?.(new Error(msg));
            return;
          }
          const sc = res.structuredContent as OpenDashboardPayload | OverviewData | undefined;
          if (sc && this.deliverInitialPayload(sc, handlers)) {
            return;
          }
          const text = extractTextContent(res);
          if (text) {
            try {
              const parsed = JSON.parse(text) as OpenDashboardPayload | OverviewData;
              this.deliverInitialPayload(parsed, handlers);
            } catch {
              // ignore non-JSON summary text
            }
          }
          break;
        }
        case 'ui/notifications/host-context-changed': {
          const ctx = params as HostContextLike;
          this.hostContext = { ...this.hostContext, ...ctx };
          this.applyHostTheme(ctx.theme, ctx.styles?.variables);
          break;
        }
        default:
          break;
      }
    };

    window.addEventListener('message', this.messageListener);

    try {
      const initResult = (await this.sendRequest('ui/initialize', {
        appCapabilities: {},
        appInfo: { name: 'agy-memory', version: '0.2.0' },
        protocolVersion: PROTOCOL_VERSION,
      })) as { hostContext?: HostContextLike } | undefined;

      if (initResult?.hostContext && typeof initResult.hostContext === 'object') {
        this.hostContext = initResult.hostContext;
        this.applyHostTheme(this.hostContext.theme, this.hostContext.styles?.variables);
      }

      this.post({ jsonrpc: '2.0', method: 'ui/notifications/initialized', params: {} });
      this.connected = true;

      if (!this.initialResultReceived) {
        this.scheduleFallback(
          this.toolInputReceived ? FALLBACK_AFTER_INPUT_MS : FALLBACK_NO_INPUT_MS,
          handlers,
        );
      }
    } catch (err) {
      this.clearFallbackTimer();
      const error = err instanceof Error ? err : new Error(String(err));
      handlers.onConnectError?.(error);
    }
  }

  isConnected(): boolean {
    return this.connected;
  }

  private async call<T>(name: string, args: Record<string, unknown> = {}): Promise<T> {
    const result = await this.sendRequest('tools/call', {
      name,
      arguments: args,
    });
    return unwrapToolResult<T>(result as CallToolResultLike, name);
  }

  getOverview(): Promise<OverviewData> {
    return this.call<OverviewData>('ui_get_overview', {});
  }

  listMemories(params: ListMemoriesParams): Promise<ListMemoriesResponse> {
    const args: Record<string, unknown> = {};
    if (params.query !== undefined && params.query.trim() !== '') args.query = params.query.trim();
    if (params.project) args.project = params.project;
    if (params.mem_type) args.mem_type = params.mem_type;
    if (params.important_only !== undefined) args.important_only = params.important_only;
    if (params.deleted_only !== undefined) args.deleted_only = params.deleted_only;
    if (params.sort_by) args.sort_by = params.sort_by;
    if (params.limit !== undefined) args.limit = params.limit;
    if (params.offset !== undefined) args.offset = params.offset;
    return this.call<ListMemoriesResponse>('ui_list_memories', args);
  }

  getMemoryDetail(id: number): Promise<MemoryDetail> {
    return this.call<MemoryDetail>('ui_get_memory_detail', { id });
  }

  mutateMemory(params: MutateMemoryParams): Promise<MutateMemoryResponse> {
    const args: Record<string, unknown> = { action: params.action };
    if (params.ids !== undefined) args.ids = params.ids;
    if (params.force_pinned !== undefined) args.force_pinned = params.force_pinned;
    return this.call<MutateMemoryResponse>('ui_mutate_memory', args);
  }

  getHandbooks(scope?: string): Promise<HandbooksResponse> {
    return this.call<HandbooksResponse>('ui_get_handbooks', scope ? { scope } : {});
  }

  getRolloutDetail(relPath: string): Promise<RolloutDetail> {
    return this.call<RolloutDetail>('ui_get_rollout_detail', { rel_path: relPath });
  }

  mutateHandbook(params: MutateHandbookParams): Promise<MutateHandbookResponse> {
    return this.call<MutateHandbookResponse>('ui_mutate_handbook', { ...params });
  }

  getOpsStatus(): Promise<OpsStatus> {
    return this.call<OpsStatus>('ui_get_ops_status', {});
  }

  triggerConsolidate(): Promise<TriggerConsolidateResult> {
    return this.call<TriggerConsolidateResult>('ui_trigger_consolidate', {});
  }

  releaseLease(runId: string): Promise<unknown> {
    return this.call<unknown>('ui_release_lease', { run_id: runId });
  }

  getConfig(): Promise<ConfigResponse> {
    return this.call<ConfigResponse>('ui_get_config', {});
  }

  saveConfig(config: ConfigData): Promise<ConfigResponse> {
    return this.call<ConfigResponse>('ui_save_config', { config });
  }

  fetchGatewayModels(params: { gateway_url: string; gateway_api_key_env?: string }): Promise<GatewayProbeResult> {
    const args: Record<string, unknown> = { gateway_url: params.gateway_url };
    if (params.gateway_api_key_env && params.gateway_api_key_env.trim() !== '') {
      args.gateway_api_key_env = params.gateway_api_key_env.trim();
    }
    return this.call<GatewayProbeResult>('ui_fetch_gateway_models', args);
  }

  checkUpdate(params: { channel?: UpdateChannel; include_engram?: boolean } = {}): Promise<UpdateCheckResult> {
    const args: Record<string, unknown> = {};
    if (params.channel) args.channel = params.channel;
    if (params.include_engram !== undefined) args.include_engram = params.include_engram;
    return this.call<UpdateCheckResult>('ui_check_update', args);
  }

  applyUpdate(params: {
    target: 'agy_memory' | 'engram';
    channel?: UpdateChannel;
    force?: boolean;
  }): Promise<UpdateApplyResult> {
    const args: Record<string, unknown> = { target: params.target };
    if (params.channel) args.channel = params.channel;
    if (params.force !== undefined) args.force = params.force;
    return this.call<UpdateApplyResult>('ui_apply_update', args);
  }

  restartServer(): Promise<RestartServerResult> {
    return this.call<RestartServerResult>('ui_restart_server', {});
  }

  scanExternalSessions(params: ScanExternalSessionsParams = {}): Promise<ExternalScanReport> {
    const args: Record<string, unknown> = {};
    if (params.sources && params.sources.length > 0) args.sources = params.sources;
    if (params.days !== undefined) args.days = params.days;
    if (params.target_repo) args.target_repo = params.target_repo;
    if (params.status_filter) args.status_filter = params.status_filter;
    if (params.query && params.query.trim() !== '') args.query = params.query.trim();
    if (params.include_archived !== undefined) args.include_archived = params.include_archived;
    if (params.include_subagents !== undefined) args.include_subagents = params.include_subagents;
    if (params.limit !== undefined) args.limit = params.limit;
    if (params.offset !== undefined) args.offset = params.offset;
    return this.call<ExternalScanReport>('ui_scan_external_sessions', args);
  }

  previewExternalSession(
    sourceKind: ExternalSourceKind,
    sourcePath: string,
    maxTurns = 16,
  ): Promise<ExternalSessionPreview> {
    return this.call<ExternalSessionPreview>('ui_preview_external_session', {
      source_kind: sourceKind,
      source_path: sourcePath,
      max_turns: maxTurns,
    });
  }

  triggerExternalImport(params: TriggerExternalImportParams): Promise<TriggerConsolidateResult> {
    const args: Record<string, unknown> = {};
    if (params.sources && params.sources.length > 0) args.sources = params.sources;
    if (params.session_ids && params.session_ids.length > 0) args.session_ids = params.session_ids;
    if (params.target_repo) args.target_repo = params.target_repo;
    if (params.days !== undefined) args.days = params.days;
    if (params.limit !== undefined) args.limit = params.limit;
    if (params.all_repos !== undefined) args.all_repos = params.all_repos;
    if (params.include_archived !== undefined) args.include_archived = params.include_archived;
    if (params.min_idle_minutes !== undefined) args.min_idle_minutes = params.min_idle_minutes;
    return this.call<TriggerConsolidateResult>('ui_trigger_external_import', args);
  }
}
