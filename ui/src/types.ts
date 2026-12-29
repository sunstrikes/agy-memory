export interface ProjectStat {
  name: string;
  active_count: number;
  search_hits: number;
}

export interface TypeStat {
  name: string;
  count: number;
}

export interface TopRecalledItem {
  id: number;
  title: string;
  project: string;
  mem_type: string;
  usage_count: number;
  last_usage: string | null;
  pinned: boolean;
}

export interface SummaryHealth {
  scope: string;
  label: string;
  exists: boolean;
  chars: number;
  max_chars: number;
  bytes?: number;
  est_tokens: number;
  max_tokens: number;
  over_budget: boolean;
  valid_v1: boolean;
  injection_count: number;
  last_injected: string | null;
}

export interface ProjectScopeMapping {
  engram_project: string;
  repo_id: string;
  label: string;
}

export interface LastConsolidation {
  finished_at: string | null;
  commit_sha: string | null;
  sessions_processed: number;
}

export interface OverviewData {
  active_memories: number;
  deleted_memories: number;
  important_memories: number;
  total_exact_recalls: number;
  total_search_hits: number;
  projects: ProjectStat[];
  project_scopes?: ProjectScopeMapping[];
  types: TypeStat[];
  top_recalled: TopRecalledItem[];
  summaries: SummaryHealth[];
  backlog_sessions: number;
  auto_consolidate_enabled: boolean;
  auto_model: string;
  manual_model: string;
  last_consolidation: LastConsolidation | null;
}

export type OverviewResponse = OverviewData;

export interface OpenDashboardPayload {
  overview: OverviewData;
  initial_memories?: ListMemoriesResponse;
  ops?: OpsStatus;
}

export type MemorySortBy = 'usage' | 'created' | 'updated';

export interface ListMemoriesParams {
  query?: string;
  project?: string;
  mem_type?: string;
  important_only?: boolean;
  deleted_only?: boolean;
  sort_by?: MemorySortBy;
  limit?: number;
  offset?: number;
}

export interface MemoryListItem {
  id: number;
  title: string;
  preview: string;
  mem_type: string;
  project: string;
  scope: string;
  topic_key: string | null;
  pinned: boolean;
  created_at: string;
  updated_at: string;
  deleted_at: string | null;
  revision_count: number;
  usage_count: number;
  last_usage: string | null;
  is_important: boolean;
}

export interface ListMemoriesResponse {
  total: number;
  limit: number;
  offset: number;
  items: MemoryListItem[];
}

export interface MemoryDetail {
  id: number;
  title: string;
  content: string;
  mem_type: string;
  project: string;
  scope: string;
  topic_key: string | null;
  pinned: boolean;
  created_at: string;
  updated_at: string;
  deleted_at: string | null;
  revision_count: number;
  duplicate_count: number;
  usage_count: number;
  last_usage: string | null;
  is_important: boolean;
  paired_rollout_rel_path: string | null;
}

export type MemoryMutationAction =
  | 'pin'
  | 'unpin'
  | 'soft_delete'
  | 'batch_soft_delete'
  | 'restore'
  | 'hard_delete'
  | 'forget';

export interface MutateMemoryParams {
  action: MemoryMutationAction;
  ids?: number[];
  force_pinned?: boolean;
}

export interface ForgetReport {
  dry_run: boolean;
  mode: string;
  target: string;
  matched_sessions: string[];
  matched_stage1: [string, string][];
  matched_rollouts: string[];
  matched_engram_ids: number[];
  deleted_sessions: number;
  deleted_stage1: number;
  deleted_rollouts: string[];
  deleted_engram_ids: number[];
  engram_errors: string[];
}

export interface MutateMemoryResponse {
  ok: boolean;
  affected: number;
  action: string;
  pinned_blocked_ids?: number[];
  forget_report?: ForgetReport;
  message?: string;
}

export interface ActiveLeaseInfo {
  run_id: string;
  repo_id: string | null;
  status: string;
  started_at: string | null;
  lease_expires_at: string | null;
}

export interface FailedSessionItem {
  conversation_id: string;
  repo_id: string | null;
  fail_count: number;
  retry_after: string | null;
  last_error: string | null;
}

export interface OpsStatus {
  active_lease: ActiveLeaseInfo | null;
  last_run?: ConsolidationRunItem | null;
  failed_sessions: FailedSessionItem[];
  backlog_global: number;
  phase1_backend: string;
  phase2_model: string;
  gateway_url: string;
  ad_hoc_notes_count: number;
}

export interface TriggerConsolidateResult {
  ok: boolean;
  started: boolean;
  pid?: number;
  active_lease?: ActiveLeaseInfo;
  message: string;
}

export interface AdHocNoteItem {
  filename: string;
  created_at: string;
  size_bytes: number;
  content: string;
}

export interface HandbookScopeItem {
  scope: string;
  label: string;
  has_summary: boolean;
  rollout_count: number;
}

export interface HandbookSummaryDoc {
  rel_path: string;
  exists: boolean;
  content: string;
  chars: number;
  max_chars: number;
  bytes?: number;
  est_tokens: number;
  max_tokens: number;
  over_budget: boolean;
  valid_v1: boolean;
  usage_count: number;
  last_usage: string | null;
}

export interface RolloutSummaryItem {
  rel_path: string;
  filename: string;
  created_at: string;
  size_bytes: number;
  usage_count: number;
  last_usage: string | null;
  paired_engram_topic: string | null;
}

export interface BaselineInfo {
  sha: string;
  short_sha: string;
  date: string;
  message: string;
  dirty_files_count: number;
}

export interface ConsolidationRunItem {
  run_id: string;
  started_at: string | null;
  finished_at: string | null;
  repo_id: string | null;
  status: string;
  duration_ms: number | null;
  sessions_processed: number;
  extracted_count: number | null;
  noop_count: number | null;
  failed_count: number | null;
  engram_synced: number;
  commit_sha: string | null;
  error_message: string | null;
}

export interface HandbooksResponse {
  selected_scope: string;
  scopes: HandbookScopeItem[];
  memory_summary: HandbookSummaryDoc;
  rollouts: RolloutSummaryItem[];
  ad_hoc_notes?: AdHocNoteItem[];
  ops?: OpsStatus;
  baseline: BaselineInfo | null;
  runs: ConsolidationRunItem[];
}

export interface RolloutDetail {
  rel_path: string;
  filename: string;
  content: string;
  created_at: string;
  size_bytes: number;
  usage_count: number;
  last_usage: string | null;
  paired_engram_topic: string | null;
}

export type MutateHandbookParams =
  | {
      action: 'delete_rollout';
      rel_path: string;
      also_soft_delete_engram?: boolean;
    }
  | {
      action: 'add_note';
      slug: string;
      content: string;
    }
  | {
      action: 'delete_note';
      filename: string;
    }
  | {
      action: 'reset_scope';
      scope: string;
    };

export interface MutateHandbookResponse {
  ok: boolean;
  action: string;
  commit_sha: string | null;
  engram_soft_deleted: number;
  stage1_deleted: number;
  message: string;
}

export type UpdateChannel = 'stable' | 'beta';

export interface UpdateConfigData {
  auto_enabled: boolean;
  channel: UpdateChannel;
  check_interval_hours: number;
}

export interface ComponentUpdateInfo {
  current_version: string | null;
  latest_version: string | null;
  latest_tag: string | null;
  update_available: boolean;
  release_url: string | null;
  release_notes: string | null;
  error: string | null;
}

export interface UpdateCheckResult {
  channel: string;
  repo: string;
  checked_at: string;
  agy_memory: ComponentUpdateInfo;
  engram: ComponentUpdateInfo | null;
  last_update_at: string | null;
  last_status: string | null;
  last_error: string | null;
}

export interface UpdateApplyResult {
  ok: boolean;
  target: string;
  updated: boolean;
  previous_version: string | null;
  installed_version: string | null;
  tag: string | null;
  rolled_back: boolean;
  message: string;
}

export type Phase1Backend = 'native' | 'gateway';
export type Phase1GatewayProtocol = 'anthropic_messages' | 'openai_responses' | 'openai_chat';

export interface Phase1ConfigData {
  backend: Phase1Backend;
  native_model: string;
  gateway_url: string;
  gateway_model: string;
  gateway_protocol: Phase1GatewayProtocol;
  gateway_api_key_env: string;
  disable_thinking: boolean;
  concurrency: number;
  fallback_to_native: boolean;
}

export interface GatewayModelInfo {
  id: string;
  display_name?: string | null;
  owned_by?: string | null;
  raw_protocol?: string | null;
  suggested_protocol: Phase1GatewayProtocol;
  api_path?: string | null;
  ratio?: string | null;
  context_window?: number | null;
  max_output_tokens?: number | null;
  supports_thinking?: boolean | null;
  price_type?: string | null;
}

export interface GatewayProbeResult {
  ok: boolean;
  endpoint: string;
  healthy: boolean;
  latency_ms: number;
  models: GatewayModelInfo[];
  error?: string | null;
}

export type Phase2ReasoningEffort = 'low' | 'medium' | 'high';

export interface Phase2ConfigData {
  gateway_model: string;
  gateway_protocol?: Phase1GatewayProtocol | '';
  disable_thinking: boolean;
  reasoning_effort: Phase2ReasoningEffort;
}

export interface AutoConsolidateConfig {
  enabled: boolean;
  model: string;
  min_sessions: number;
  max_hours: number;
  cooldown_minutes: number;
  min_idle_minutes?: number;
  max_fail_count?: number;
}

export type ExternalSourceKind = 'claude_code' | 'dsh' | 'codex';

export interface ExternalSourceToggle {
  enabled: boolean;
  roots: string[];
}

export interface CodexExternalSourceToggle {
  enabled: boolean;
  roots: string[];
  include_archived: boolean;
}

export interface ExternalSourcesConfigData {
  claude_code: ExternalSourceToggle;
  dsh: ExternalSourceToggle;
  codex: CodexExternalSourceToggle;
}

export interface ExternalSessionItem {
  conversation_id: string;
  source_kind: ExternalSourceKind;
  source_label: string;
  source_id: string;
  source_path: string;
  title: string;
  cwd: string | null;
  repo_id: string | null;
  git_branch: string | null;
  created_at: string | null;
  updated_at: string | null;
  mtime: number;
  size_bytes: number;
  import_status: string;
  fail_count: number;
  last_error: string | null;
  active_lock: boolean;
}

export interface ExternalSourceStats {
  source_kind: ExternalSourceKind;
  label: string;
  enabled_for_auto: boolean;
  roots: string[];
  roots_exist: boolean;
  total_files: number;
  pending_count: number;
  new_count: number;
  updated_count: number;
  imported_count: number;
  forgotten_count: number;
  active_count: number;
  failed_count: number;
  skipped_count: number;
}

export interface ScanExternalSessionsParams {
  sources?: ExternalSourceKind[];
  days?: number;
  target_repo?: string;
  status_filter?: string;
  query?: string;
  include_archived?: boolean;
  include_subagents?: boolean;
  limit?: number;
  offset?: number;
}

export interface ExternalScanReport {
  sources: ExternalSourceStats[];
  repos: string[];
  total_matched: number;
  limit: number;
  offset: number;
  items: ExternalSessionItem[];
}

export interface ExternalPreviewTurn {
  role: string;
  tier: string;
  created_at: string | null;
  text: string;
}

export interface ExternalSessionPreview {
  conversation_id: string;
  source_kind: ExternalSourceKind;
  source_label: string;
  source_path: string;
  title: string | null;
  cwd: string | null;
  repo_id: string | null;
  git_branch: string | null;
  first_ts: string | null;
  last_ts: string | null;
  user_turns: number;
  total_entries: number;
  size_bytes: number;
  turns: ExternalPreviewTurn[];
}

export interface TriggerExternalImportParams {
  sources?: ExternalSourceKind[];
  session_ids?: string[];
  target_repo?: string;
  days?: number;
  limit?: number;
  all_repos?: boolean;
  include_archived?: boolean;
  min_idle_minutes?: number;
}

export interface ConfigData {
  auto_consolidate: AutoConsolidateConfig;
  manual_consolidate: {
    model: string;
  };
  phase1: Phase1ConfigData;
  phase2: Phase2ConfigData;
  update: UpdateConfigData;
  external_sources?: ExternalSourcesConfigData;
}

export interface EnvOverrideInfo {
  env_var: string;
  value: string;
}

export interface RuntimeStatus {
  running_version: string;
  binary_path: string | null;
  binary_stale: boolean;
  stale_reason: 'deleted' | 'replaced' | null;
}

export interface RestartServerResult {
  ok: boolean;
  restarting: boolean;
  binary_path: string | null;
  running_version: string;
  message: string;
}

export interface ConfigResponse {
  config: ConfigData;
  effective: ConfigData;
  env_overrides: Record<string, EnvOverrideInfo>;
  config_path: string;
  model_presets: string[];
  runtime?: RuntimeStatus;
  saved?: boolean;
}

export type ActiveTab = 'overview' | 'handbooks' | 'import' | 'config';

export const DEFAULT_EXTERNAL_SOURCES: ExternalSourcesConfigData = {
  claude_code: {
    enabled: false,
    roots: [],
  },
  dsh: {
    enabled: false,
    roots: [],
  },
  codex: {
    enabled: false,
    roots: [],
    include_archived: false,
  },
};

export const DEFAULT_CONFIG: ConfigData = {
  auto_consolidate: {
    enabled: true,
    model: 'Gemini Helium (Low)',
    min_sessions: 5,
    max_hours: 24,
    cooldown_minutes: 60,
    min_idle_minutes: 10,
    max_fail_count: 3,
  },
  manual_consolidate: {
    model: 'Gemini Helium (Medium)',
  },
  phase1: {
    backend: 'native',
    native_model: 'Gemini Helium (Low)',
    gateway_url: 'http://127.0.0.1:8241',
    gateway_model: '',
    gateway_protocol: 'openai_responses',
    gateway_api_key_env: '',
    disable_thinking: true,
    concurrency: 6,
    fallback_to_native: true,
  },
  phase2: {
    gateway_model: '',
    gateway_protocol: '',
    disable_thinking: false,
    reasoning_effort: 'medium',
  },
  update: {
    auto_enabled: true,
    channel: 'stable',
    check_interval_hours: 24,
  },
  external_sources: {
    claude_code: { enabled: false, roots: [] },
    dsh: { enabled: false, roots: [] },
    codex: { enabled: false, roots: [], include_archived: false },
  },
};
