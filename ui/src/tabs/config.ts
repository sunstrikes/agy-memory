import {
  DEFAULT_CONFIG,
  DEFAULT_EXTERNAL_SOURCES,
  type ConfigData,
  type ConfigResponse,
  type EnvOverrideInfo,
  type ExternalSourcesConfigData,
  type GatewayModelInfo,
  type GatewayProbeResult,
  type Phase1Backend,
  type Phase1GatewayProtocol,
  type Phase2ReasoningEffort,
  type UpdateChannel,
  type UpdateCheckResult,
} from '../types';
import { escapeHtml, formatLocalTime, ICONS } from '../utils';

export interface ConfigTabCallbacks {
  onSave: (config: ConfigData) => Promise<void>;
  onFetchGatewayModels: (gatewayUrl: string, gatewayApiKeyEnv: string) => Promise<void>;
  onCheckUpdate: (channel: UpdateChannel) => Promise<void>;
  onApplyUpdate: (target: 'agy_memory' | 'engram', channel: UpdateChannel) => Promise<void>;
  onRestartServer: () => Promise<void>;
  onResetDefaults?: () => void;
}

export interface ConfigViewModel {
  data: ConfigResponse | null;
  loading: boolean;
  saving: boolean;
  error: string | null;
  gatewayProbe: GatewayProbeResult | null;
  fetchingGatewayModels: boolean;
  updateCheck: UpdateCheckResult | null;
  updateFeedback: { ok: boolean; target: 'agy_memory' | 'engram'; message: string } | null;
  checkingUpdate: boolean;
  updatingTarget: 'agy_memory' | 'engram' | null;
  restarting: boolean;
}

const CUSTOM_SENTINEL = '__custom__';
const ENV_VAR_RE = /^[A-Za-z_][A-Za-z0-9_]*$/;

function normalizeExternalSources(src?: ExternalSourcesConfigData): ExternalSourcesConfigData {
  return {
    claude_code: {
      enabled: Boolean(src?.claude_code?.enabled ?? DEFAULT_EXTERNAL_SOURCES.claude_code.enabled),
      roots: [...(src?.claude_code?.roots ?? [])],
    },
    dsh: {
      enabled: Boolean(src?.dsh?.enabled ?? DEFAULT_EXTERNAL_SOURCES.dsh.enabled),
      roots: [...(src?.dsh?.roots ?? [])],
    },
    codex: {
      enabled: Boolean(src?.codex?.enabled ?? DEFAULT_EXTERNAL_SOURCES.codex.enabled),
      roots: [...(src?.codex?.roots ?? [])],
      include_archived: Boolean(
        src?.codex?.include_archived ?? DEFAULT_EXTERNAL_SOURCES.codex.include_archived,
      ),
    },
  };
}

function parseRootsInput(raw: string): string[] {
  return raw
    .split(/[\n,]/)
    .map((s) => s.trim())
    .filter((s) => s.length > 0);
}

function rootsEqual(a: string[], b: string[]): boolean {
  return a.length === b.length && a.every((v, i) => v === b[i]);
}

function cloneConfig(c: ConfigData): ConfigData {
  return {
    auto_consolidate: {
      ...DEFAULT_CONFIG.auto_consolidate,
      ...c.auto_consolidate,
      min_idle_minutes:
        c.auto_consolidate.min_idle_minutes ?? DEFAULT_CONFIG.auto_consolidate.min_idle_minutes ?? 10,
      max_fail_count:
        c.auto_consolidate.max_fail_count ?? DEFAULT_CONFIG.auto_consolidate.max_fail_count ?? 3,
    },
    manual_consolidate: { ...c.manual_consolidate },
    phase1: { ...DEFAULT_CONFIG.phase1, ...(c.phase1 ?? {}) },
    phase2: {
      ...DEFAULT_CONFIG.phase2,
      ...(c.phase2 ?? {}),
      gateway_protocol: c.phase2?.gateway_protocol ?? '',
    },
    update: { ...(c.update ?? DEFAULT_CONFIG.update) },
    external_sources: normalizeExternalSources(c.external_sources),
  };
}

function configsEqual(a: ConfigData, b: ConfigData): boolean {
  const ap = { ...DEFAULT_CONFIG.phase1, ...(a.phase1 ?? {}) };
  const bp = { ...DEFAULT_CONFIG.phase1, ...(b.phase1 ?? {}) };
  const ap2 = { ...DEFAULT_CONFIG.phase2, ...(a.phase2 ?? {}) };
  const bp2 = { ...DEFAULT_CONFIG.phase2, ...(b.phase2 ?? {}) };
  const au = a.update ?? DEFAULT_CONFIG.update;
  const bu = b.update ?? DEFAULT_CONFIG.update;
  const aa = { ...DEFAULT_CONFIG.auto_consolidate, ...a.auto_consolidate };
  const ba = { ...DEFAULT_CONFIG.auto_consolidate, ...b.auto_consolidate };
  const ae = normalizeExternalSources(a.external_sources);
  const be = normalizeExternalSources(b.external_sources);
  return (
    aa.enabled === ba.enabled &&
    aa.model === ba.model &&
    aa.min_sessions === ba.min_sessions &&
    aa.max_hours === ba.max_hours &&
    aa.cooldown_minutes === ba.cooldown_minutes &&
    (aa.min_idle_minutes ?? 10) === (ba.min_idle_minutes ?? 10) &&
    (aa.max_fail_count ?? 3) === (ba.max_fail_count ?? 3) &&
    a.manual_consolidate.model === b.manual_consolidate.model &&
    ap.backend === bp.backend &&
    ap.native_model === bp.native_model &&
    ap.gateway_url === bp.gateway_url &&
    ap.gateway_model === bp.gateway_model &&
    ap.gateway_protocol === bp.gateway_protocol &&
    ap.gateway_api_key_env === bp.gateway_api_key_env &&
    ap.disable_thinking === bp.disable_thinking &&
    ap.concurrency === bp.concurrency &&
    ap.fallback_to_native === bp.fallback_to_native &&
    ap2.gateway_model === bp2.gateway_model &&
    (ap2.gateway_protocol ?? '') === (bp2.gateway_protocol ?? '') &&
    ap2.disable_thinking === bp2.disable_thinking &&
    ap2.reasoning_effort === bp2.reasoning_effort &&
    au.auto_enabled === bu.auto_enabled &&
    au.channel === bu.channel &&
    au.check_interval_hours === bu.check_interval_hours &&
    ae.claude_code.enabled === be.claude_code.enabled &&
    rootsEqual(ae.claude_code.roots, be.claude_code.roots) &&
    ae.dsh.enabled === be.dsh.enabled &&
    rootsEqual(ae.dsh.roots, be.dsh.roots) &&
    ae.codex.enabled === be.codex.enabled &&
    ae.codex.include_archived === be.codex.include_archived &&
    rootsEqual(ae.codex.roots, be.codex.roots)
  );
}

function formatGatewayModelLabel(m: GatewayModelInfo): string {
  const name = m.display_name && m.display_name !== m.id ? `${m.display_name} [${m.id}]` : m.id;
  const meta: string[] = [];
  if (m.ratio) meta.push(m.ratio);
  if (m.context_window) meta.push(`${Math.round(m.context_window / 1000)}k ctx`);
  meta.push(m.suggested_protocol);
  return `${name} (${meta.join(', ')})`;
}

function findOverride(
  overrides: Record<string, EnvOverrideInfo>,
  dotKey: string,
  envVarName: string,
): EnvOverrideInfo | null {
  if (overrides[dotKey]) return overrides[dotKey];
  for (const val of Object.values(overrides)) {
    if (val && val.env_var === envVarName) return val;
  }
  return null;
}

export class ConfigTabView {
  private container: HTMLElement | null = null;
  private callbacks: ConfigTabCallbacks;
  private draft: ConfigData = cloneConfig(DEFAULT_CONFIG);
  private draftAutoCustom = false;
  private draftManualCustom = false;
  private draftPhase1NativeCustom = false;
  private draftGatewayModelCustom = false;
  private draftPhase2GwModelCustom = false;
  private phase2ProtoExplicit = false;
  private initializedFromServer = false;
  private activeNavKey: 'p1' | 'auto' | 'p2' | 'external' | 'update' = 'p1';
  private lastVm: ConfigViewModel | null = null;
  private validationError: string | null = null;

  constructor(callbacks: ConfigTabCallbacks) {
    this.callbacks = callbacks;
  }

  resetFromServer(res: ConfigResponse): void {
    this.draft = cloneConfig(res.config);
    const presets = res.model_presets ?? [];
    this.draftAutoCustom = !presets.includes(this.draft.auto_consolidate.model);
    this.draftManualCustom = !presets.includes(this.draft.manual_consolidate.model);
    this.draftPhase1NativeCustom = !presets.includes(this.draft.phase1.native_model);
    this.draftGatewayModelCustom = false;
    this.draftPhase2GwModelCustom = false;
    this.phase2ProtoExplicit = Boolean((this.draft.phase2.gateway_protocol ?? '').trim());
    this.initializedFromServer = true;
    this.validationError = null;
  }

  mount(container: HTMLElement, vm: ConfigViewModel): void {
    this.container = container;
    this.update(vm);
  }

  update(vm: ConfigViewModel): void {
    this.lastVm = vm;
    if (vm.data && !this.initializedFromServer) {
      this.resetFromServer(vm.data);
    }
    this.render();
  }

  private render(): void {
    if (!this.container || !this.lastVm) return;
    const vm = this.lastVm;

    if (vm.error) {
      this.container.innerHTML = `
        <div class="banner banner-danger">${ICONS.warning}<span>${escapeHtml(vm.error)}</span></div>
      `;
      return;
    }

    if (vm.loading && !vm.data) {
      this.container.innerHTML = `
        <div class="ledger-panel"><div class="empty-state"><div class="empty-title">正在读取配置…</div></div></div>
      `;
      return;
    }

    const data = vm.data;
    if (!data) return;

    const presets = data.model_presets ?? [];
    const overrides = data.env_overrides ?? {};
    const overrideCount = Object.keys(overrides).length;
    const dirty = !configsEqual(this.draft, data.config);

    const ovEnabled = findOverride(overrides, 'auto_consolidate.enabled', 'AGY_MEMORY_AUTO_CONSOLIDATE');
    const ovAutoModel = findOverride(overrides, 'auto_consolidate.model', 'AGY_MEMORY_AUTO_MODEL');
    const ovMinSessions = findOverride(
      overrides,
      'auto_consolidate.min_sessions',
      'AGY_MEMORY_AUTO_CONSOLIDATE_MIN_SESSIONS',
    );
    const ovMaxHours = findOverride(
      overrides,
      'auto_consolidate.max_hours',
      'AGY_MEMORY_AUTO_CONSOLIDATE_MAX_HOURS',
    );
    const ovCooldown = findOverride(
      overrides,
      'auto_consolidate.cooldown_minutes',
      'AGY_MEMORY_AUTO_CONSOLIDATE_COOLDOWN_MINUTES',
    );
    const ovMinIdle = findOverride(
      overrides,
      'auto_consolidate.min_idle_minutes',
      'AGY_MEMORY_MIN_IDLE_MINUTES',
    );
    const ovMaxFail = findOverride(
      overrides,
      'auto_consolidate.max_fail_count',
      'AGY_MEMORY_MAX_FAIL_COUNT',
    );
    const ovManualModel = findOverride(overrides, 'manual_consolidate.model', 'AGY_MEMORY_MANUAL_MODEL');
    const ovP2GwModel = findOverride(overrides, 'phase2.gateway_model', 'AGY_MEMORY_PHASE2_GATEWAY_MODEL');
    const ovP2GwProto = findOverride(overrides, 'phase2.gateway_protocol', 'AGY_MEMORY_PHASE2_GATEWAY_PROTOCOL');
    const ovP2NoThink = findOverride(overrides, 'phase2.disable_thinking', 'AGY_MEMORY_PHASE2_DISABLE_THINKING');
    const ovP2Effort = findOverride(overrides, 'phase2.reasoning_effort', 'AGY_MEMORY_PHASE2_REASONING_EFFORT');
    const ovP1Backend = findOverride(overrides, 'phase1.backend', 'AGY_MEMORY_PHASE1_BACKEND');
    const ovP1NativeModel = findOverride(overrides, 'phase1.native_model', 'AGY_MEMORY_PHASE1_MODEL');
    const ovP1GwUrl = findOverride(overrides, 'phase1.gateway_url', 'AGY_MEMORY_PHASE1_GATEWAY_URL');
    const ovP1GwModel = findOverride(overrides, 'phase1.gateway_model', 'AGY_MEMORY_PHASE1_GATEWAY_MODEL');
    const ovP1GwProto = findOverride(overrides, 'phase1.gateway_protocol', 'AGY_MEMORY_PHASE1_GATEWAY_PROTOCOL');
    const ovP1GwKeyEnv = findOverride(overrides, 'phase1.gateway_api_key_env', 'AGY_MEMORY_PHASE1_GATEWAY_API_KEY_ENV');
    const ovP1Concurrency = findOverride(overrides, 'phase1.concurrency', 'AGY_MEMORY_PHASE1_CONCURRENCY');
    const ovUpdateEnabled = findOverride(overrides, 'update.auto_enabled', 'AGY_MEMORY_AUTO_UPDATE');
    const ovUpdateChannel = findOverride(overrides, 'update.channel', 'AGY_MEMORY_UPDATE_CHANNEL');
    const ovExtClaude = findOverride(
      overrides,
      'external_sources.claude_code.enabled',
      'AGY_MEMORY_EXTERNAL_CLAUDE_ENABLED',
    );
    const ovExtDsh = findOverride(
      overrides,
      'external_sources.dsh.enabled',
      'AGY_MEMORY_EXTERNAL_DSH_ENABLED',
    );
    const ovExtCodex = findOverride(
      overrides,
      'external_sources.codex.enabled',
      'AGY_MEMORY_EXTERNAL_CODEX_ENABLED',
    );
    const ovExtCodexArchived = findOverride(
      overrides,
      'external_sources.codex.include_archived',
      'AGY_MEMORY_EXTERNAL_CODEX_INCLUDE_ARCHIVED',
    );
    const extCfg = normalizeExternalSources(this.draft.external_sources);
    const extEnabledCount =
      (extCfg.claude_code.enabled ? 1 : 0) +
      (extCfg.dsh.enabled ? 1 : 0) +
      (extCfg.codex.enabled ? 1 : 0);

    const gwProbe = vm.gatewayProbe;
    const gwModels = gwProbe?.ok ? gwProbe.models : [];
    const isGateway = this.draft.phase1.backend === 'gateway';
    const curGwModel = this.draft.phase1.gateway_model;
    const curGwInList = gwModels.some((m) => m.id === curGwModel);
    const curP2GwModel = this.draft.phase2.gateway_model;
    const curP2GwProto = this.draft.phase2.gateway_protocol ?? '';
    const curP2GwInList = gwModels.some((m) => m.id === curP2GwModel);
    const effectiveP2GwModel = curP2GwModel.trim() || curGwModel.trim();

    const buildPhase2GwModelOptions = () => {
      let html = `<option value="" ${!this.draftPhase2GwModelCustom && curP2GwModel === '' ? 'selected' : ''}>跟随 Phase 1 模型</option>`;
      if (curP2GwModel && !curP2GwInList && !this.draftPhase2GwModelCustom) {
        html += `<option value="${escapeHtml(curP2GwModel)}" selected>${escapeHtml(curP2GwModel)} (当前已保存)</option>`;
      }
      for (const m of gwModels) {
        html += `<option value="${escapeHtml(m.id)}" ${!this.draftPhase2GwModelCustom && curP2GwModel === m.id ? 'selected' : ''}>${escapeHtml(
          formatGatewayModelLabel(m),
        )}</option>`;
      }
      html += `<option value="${CUSTOM_SENTINEL}" ${this.draftPhase2GwModelCustom ? 'selected' : ''}>手动输入精确 ID…</option>`;
      return html;
    };

    const buildGatewayModelOptions = () => {
      const placeholderSelected = !this.draftGatewayModelCustom && curGwModel === '';
      let html = `<option value="" ${placeholderSelected ? 'selected' : ''}>请选择网关精确模型 ID</option>`;
      if (curGwModel && !curGwInList && !this.draftGatewayModelCustom) {
        html += `<option value="${escapeHtml(curGwModel)}" selected>${escapeHtml(curGwModel)} (当前已保存，网关未返回)</option>`;
      }
      for (const m of gwModels) {
        const selected = !this.draftGatewayModelCustom && curGwModel === m.id;
        html += `<option value="${escapeHtml(m.id)}" ${selected ? 'selected' : ''}>${escapeHtml(
          formatGatewayModelLabel(m),
        )}</option>`;
      }
      html += `<option value="${CUSTOM_SENTINEL}" ${this.draftGatewayModelCustom ? 'selected' : ''}>手动输入精确 ID…</option>`;
      return html;
    };

    const renderOverrideBadge = (ov: EnvOverrideInfo | null) =>
      ov
        ? `<div class="env-override-badge">${ICONS.warning}<span>环境变量覆盖中：<span class="mono">${escapeHtml(
            ov.env_var,
          )}=${escapeHtml(ov.value)}</span></span></div>`
        : '';

    const buildModelOptions = (selectedValue: string, isCustom: boolean) => {
      const opts = presets
        .map(
          (m) =>
            `<option value="${escapeHtml(m)}" ${!isCustom && selectedValue === m ? 'selected' : ''}>${escapeHtml(
              m,
            )}</option>`,
        )
        .join('');
      return `${opts}<option value="${CUSTOM_SENTINEL}" ${isCustom ? 'selected' : ''}>自定义…</option>`;
    };

    this.container.innerHTML = `
      <div class="config-layout">
        <aside class="config-nav" aria-label="设置目录">
          <nav class="config-nav-list">
            <button type="button" class="config-nav-btn ${this.activeNavKey === 'p1' ? 'active' : ''}" data-cfg-jump="p1">
              <span>Phase 1 提取引擎</span>
              <span class="tag ${isGateway ? 'tag-accent' : 'tag-neutral'}">${isGateway ? '网关' : '原生'}</span>
            </button>
            <button type="button" class="config-nav-btn ${this.activeNavKey === 'auto' ? 'active' : ''}" data-cfg-jump="auto">
              <span>后台自动整理</span>
              <span class="tag ${this.draft.auto_consolidate.enabled ? 'tag-jade' : 'tag-neutral'}">${
                this.draft.auto_consolidate.enabled ? '开' : '停'
              }</span>
            </button>
            <button type="button" class="config-nav-btn ${this.activeNavKey === 'p2' ? 'active' : ''}" data-cfg-jump="p2">
              <span>Phase 2 手册合并</span>
            </button>
            <button type="button" class="config-nav-btn ${this.activeNavKey === 'external' ? 'active' : ''}" data-cfg-jump="external">
              <span>外部会话源</span>
              <span class="tag ${extEnabledCount > 0 ? 'tag-jade' : 'tag-neutral'}">${extEnabledCount}/3</span>
            </button>
            <button type="button" class="config-nav-btn ${this.activeNavKey === 'update' ? 'active' : ''}" data-cfg-jump="update">
              <span>版本与更新</span>
              ${data.runtime?.binary_stale ? `<span class="tag tag-brass">待重启</span>` : ''}
            </button>
          </nav>

          <div class="config-nav-meta">
            <span>配置文件路径</span>
            <span class="mono config-path-val">${escapeHtml(data.config_path)}</span>
            <span>保存后在下一次 SessionStart 与 /consolidate-memory 生效，无需重启 Antigravity。</span>
            ${
              overrideCount > 0
                ? `<span class="text-brass">当前有 ${overrideCount} 项环境变量覆盖生效中</span>`
                : ''
            }
          </div>
        </aside>

        <div class="config-main">
          ${
            overrideCount > 0
              ? `<div class="banner banner-warning">
                  ${ICONS.warning}
                  <span>检测到 <strong>${overrideCount}</strong> 项环境变量正在覆盖配置文件（优先级：环境变量 &gt; config.json &gt; 默认值）。修改下方表单仍可保存至磁盘，但运行时将以环境变量为准。</span>
                </div>`
              : ''
          }

          ${
            this.validationError
              ? `<div class="banner banner-danger">${ICONS.warning}<span>${escapeHtml(
                  this.validationError,
                )}</span></div>`
              : ''
          }

          <section class="config-section" id="cfg-card-p1">
            <div class="config-section-head">
              <h3 class="config-section-title">Phase 1 记忆提取引擎</h3>
              <span class="tag ${isGateway ? 'tag-accent' : 'tag-neutral'}">${isGateway ? '网关直连' : '原生剥离代理'}</span>
            </div>

            <div class="form-row">
              <label class="form-label" for="cfg-p1-backend">
                <span>提取方式</span>
                <span class="form-hint">选择 Antigravity 原生 Gemini 模型，或连接本地/外部网关直调 API</span>
              </label>
              <div class="form-control">
                <select id="cfg-p1-backend" class="select-input input-wide" data-cfg-p1-backend>
                  <option value="native" ${this.draft.phase1.backend === 'native' ? 'selected' : ''}>
                    Gemini 原生模型（Antigravity 剥离代理）
                  </option>
                  <option value="gateway" ${this.draft.phase1.backend === 'gateway' ? 'selected' : ''}>
                    连接网关直调 API（Codex Phase 1 同构）
                  </option>
                </select>
                ${renderOverrideBadge(ovP1Backend)}
              </div>
            </div>

            ${
              this.draft.phase1.backend === 'native'
                ? `
                  <div class="form-row">
                    <label class="form-label" for="cfg-p1-native-model">
                      <span>Phase 1 原生模型</span>
                      <span class="form-hint">通过插件剥离版 agy-memory-phase1-extractor 提取（推荐 Low 档位）</span>
                    </label>
                    <div class="form-control">
                      <div class="form-inline">
                        <select id="cfg-p1-native-model" class="select-input input-med" data-cfg-p1-native-select>
                          ${buildModelOptions(this.draft.phase1.native_model, this.draftPhase1NativeCustom)}
                        </select>
                        ${
                          this.draftPhase1NativeCustom
                            ? `<input
                                type="text"
                                class="text-input input-med"
                                data-cfg-p1-native-custom
                                value="${escapeHtml(this.draft.phase1.native_model)}"
                                placeholder="输入原生模型名称"
                              />`
                            : ''
                        }
                      </div>
                      ${renderOverrideBadge(ovP1NativeModel)}
                    </div>
                  </div>
                `
                : `
                  <div class="form-row">
                    <label class="form-label" for="cfg-p1-gw-url">
                      <span>网关地址</span>
                      <span class="form-hint">例如本地 codex-mixin 网关 http://127.0.0.1:8241（回环地址自动绕过代理）</span>
                    </label>
                    <div class="form-control">
                      <div class="form-inline">
                        <input
                          id="cfg-p1-gw-url"
                          type="text"
                          class="text-input mono input-med"
                          data-cfg-p1-gw-url
                          value="${escapeHtml(this.draft.phase1.gateway_url)}"
                          placeholder="http://127.0.0.1:8241"
                        />
                        <button type="button" class="btn btn-primary" data-cfg-gw-fetch ${
                          vm.fetchingGatewayModels ? 'disabled' : ''
                        }>
                          ${vm.fetchingGatewayModels ? '正在连接…' : '连接并获取模型'}
                        </button>
                      </div>
                      ${renderOverrideBadge(ovP1GwUrl)}
                    </div>
                  </div>

                  <div class="form-row">
                    <label class="form-label" for="cfg-p1-gw-key-env">
                      <span>API Key 环境变量名（可选）</span>
                      <span class="form-hint">仅填写环境变量名（如 DEEPSEEK_API_KEY），不存明文密钥；本地网关可留空</span>
                    </label>
                    <div class="form-control">
                      <input
                        id="cfg-p1-gw-key-env"
                        type="text"
                        class="text-input mono input-med"
                        data-cfg-p1-gw-key-env
                        value="${escapeHtml(this.draft.phase1.gateway_api_key_env)}"
                        placeholder="留空（本地网关免鉴权）"
                      />
                      ${renderOverrideBadge(ovP1GwKeyEnv)}
                    </div>
                  </div>

                  ${
                    gwProbe
                      ? gwProbe.ok
                        ? `<div class="banner banner-info">
                            <span>已连接 <span class="mono">${escapeHtml(gwProbe.endpoint)}</span>（${gwProbe.latency_ms}ms），从 <span class="mono">/v1/models</span> 拉取到 <strong>${gwModels.length}</strong> 个模型。选定后点击底部「保存配置」。</span>
                          </div>`
                        : `<div class="banner banner-danger">
                            ${ICONS.warning}
                            <span>连接失败：${escapeHtml(gwProbe.error || '未知错误')}</span>
                          </div>`
                      : `<div class="muted">点击上方「连接并获取模型」实时拉取可用模型列表，由你直接选定精确模型 ID。</div>`
                  }

                  <div class="form-row">
                    <label class="form-label" for="cfg-p1-gw-model">
                      <span>网关模型（精确 ID）</span>
                      <span class="form-hint">直传所选精确 ID，不做前缀或别名映射</span>
                    </label>
                    <div class="form-control">
                      <div class="form-inline">
                        ${
                          gwModels.length > 0
                            ? `<select id="cfg-p1-gw-model" class="select-input mono input-wide" data-cfg-p1-gw-model-select>
                                ${buildGatewayModelOptions()}
                              </select>`
                            : ''
                        }
                        ${
                          gwModels.length === 0 || this.draftGatewayModelCustom
                            ? `<input
                                id="${gwModels.length === 0 ? 'cfg-p1-gw-model' : 'cfg-p1-gw-model-custom'}"
                                type="text"
                                class="text-input mono input-wide"
                                data-cfg-p1-gw-model-input
                                value="${escapeHtml(this.draft.phase1.gateway_model)}"
                                placeholder="${
                                  gwModels.length === 0
                                    ? '先点「连接并获取模型」获取并选择'
                                    : '输入网关精确模型 ID'
                                }"
                              />`
                            : ''
                        }
                      </div>
                      ${renderOverrideBadge(ovP1GwModel)}
                    </div>
                  </div>

                  <div class="form-row">
                    <label class="form-label" for="cfg-p1-gw-proto">
                      <span>接口协议</span>
                      <span class="form-hint">默认推荐 OpenAI Responses（原生 strict JSON Schema），可按需切换</span>
                    </label>
                    <div class="form-control">
                      <select id="cfg-p1-gw-proto" class="select-input input-wide" data-cfg-p1-gw-proto>
                        <option value="openai_responses" ${
                          this.draft.phase1.gateway_protocol === 'openai_responses' ? 'selected' : ''
                        }>OpenAI Responses (/v1/responses, SSE + strict schema)</option>
                        <option value="anthropic_messages" ${
                          this.draft.phase1.gateway_protocol === 'anthropic_messages' ? 'selected' : ''
                        }>Anthropic Messages (/v1/messages)</option>
                        <option value="openai_chat" ${
                          this.draft.phase1.gateway_protocol === 'openai_chat' ? 'selected' : ''
                        }>OpenAI Chat Completions (/v1/chat/completions)</option>
                      </select>
                      ${renderOverrideBadge(ovP1GwProto)}
                    </div>
                  </div>

                  <div class="form-row">
                    <label class="form-label">
                      <span>关闭思考 / 低推理档位</span>
                      <span class="form-hint">/v1/messages 传 thinking: disabled；/v1/responses 省略 reasoning 以提速省费</span>
                    </label>
                    <div class="form-control">
                      <label class="switch">
                        <input type="checkbox" data-cfg-p1-no-think ${this.draft.phase1.disable_thinking ? 'checked' : ''} />
                        <span class="switch-track"></span>
                        <span>${this.draft.phase1.disable_thinking ? '已开启（推荐）' : '使用模型默认思考'}</span>
                      </label>
                    </div>
                  </div>

                  <div class="form-row">
                    <label class="form-label" for="cfg-p1-concurrency">
                      <span>并发提取数</span>
                      <span class="form-hint">Rust CLI 并行调用网关的最大并发数（1–8）</span>
                    </label>
                    <div class="form-control">
                      <div class="form-inline">
                        <input
                          id="cfg-p1-concurrency"
                          type="number"
                          min="1"
                          max="8"
                          step="1"
                          class="text-input input-narrow"
                          data-cfg-p1-concurrency
                          value="${this.draft.phase1.concurrency}"
                        />
                        <span class="muted">并发</span>
                      </div>
                      ${renderOverrideBadge(ovP1Concurrency)}
                    </div>
                  </div>

                  <div class="form-row">
                    <label class="form-label">
                      <span>网关不可用时自动降级</span>
                      <span class="form-hint">手动 /consolidate-memory 时退回原生代理；后台无头任务不可用时静默跳过</span>
                    </label>
                    <div class="form-control">
                      <label class="switch">
                        <input type="checkbox" data-cfg-p1-fallback ${
                          this.draft.phase1.fallback_to_native ? 'checked' : ''
                        } />
                        <span class="switch-track"></span>
                        <span>${this.draft.phase1.fallback_to_native ? '自动降级到原生模型' : '直接报错中止'}</span>
                      </label>
                    </div>
                  </div>
                `
            }
          </section>

          <section class="config-section" id="cfg-card-auto">
            <div class="config-section-head">
              <h3 class="config-section-title">后台自动整理触发 (SessionStart)</h3>
              <span class="tag ${isGateway ? 'tag-accent' : 'tag-neutral'}">${isGateway ? '无头网关直连' : '原生子 Agent'}</span>
            </div>

            <div class="form-row">
              <label class="form-label">
                <span>自动整理总开关</span>
                <span class="form-hint">${
                  isGateway
                    ? '满足全局积压或时间阈值时，由 SessionStart 直接拉起无头 agy-memory consolidate auto'
                    : '当前仓库满足积压或时间阈值时，注入 &lt;auto-consolidate-due&gt; 触发后台子 Agent 整理'
                }</span>
              </label>
              <div class="form-control">
                <label class="switch">
                  <input type="checkbox" data-cfg-enabled ${this.draft.auto_consolidate.enabled ? 'checked' : ''} />
                  <span class="switch-track"></span>
                  <span>${this.draft.auto_consolidate.enabled ? '已开启' : '已暂停'}</span>
                </label>
                ${renderOverrideBadge(ovEnabled)}
              </div>
            </div>

            ${
              isGateway
                ? `
                  <div class="form-row">
                    <label class="form-label">
                      <span>执行模型（复用网关）</span>
                      <span class="form-hint">网关模式下直接复用 Phase 1 与 Phase 2 网关模型，不启动子 Agent</span>
                    </label>
                    <div class="form-control">
                      <div class="form-inline">
                        <span class="tag tag-neutral">Phase 1</span>
                        <span class="mono" data-cfg-auto-p1-model>${escapeHtml(curGwModel.trim() || '未选择')}</span>
                        <button type="button" class="btn btn-sm" data-cfg-jump="p1">调整</button>
                      </div>
                      <div class="form-inline">
                        <span class="tag tag-neutral">Phase 2</span>
                        <span class="mono" data-cfg-auto-p2-model>${escapeHtml(effectiveP2GwModel || '未选择')}</span>
                        <span class="muted" data-cfg-auto-p2-follow>${curP2GwModel.trim() ? '' : '（跟随 Phase 1）'}</span>
                        <button type="button" class="btn btn-sm" data-cfg-jump="p2">调整</button>
                      </div>
                      ${
                        this.draft.phase1.fallback_to_native
                          ? '<span class="form-hint">后台无头进程无法拉起子 Agent，网关不可用时本次触发将静默跳过。</span>'
                          : ''
                      }
                    </div>
                  </div>
                `
                : `
                  <div class="form-row">
                    <label class="form-label" for="cfg-auto-model">
                      <span>后台自动整理模型</span>
                      <span class="form-hint">供后台 Memory Consolidator 子 Agent 使用</span>
                    </label>
                    <div class="form-control">
                      <div class="form-inline">
                        <select id="cfg-auto-model" class="select-input input-med" data-cfg-auto-select>
                          ${buildModelOptions(this.draft.auto_consolidate.model, this.draftAutoCustom)}
                        </select>
                        ${
                          this.draftAutoCustom
                            ? `<input
                                type="text"
                                class="text-input input-med"
                                data-cfg-auto-custom
                                value="${escapeHtml(this.draft.auto_consolidate.model)}"
                                placeholder="输入自定义模型名称"
                              />`
                            : ''
                        }
                      </div>
                      ${renderOverrideBadge(ovAutoModel)}
                    </div>
                  </div>
                `
            }

            <div class="form-row">
              <label class="form-label" for="cfg-min-sessions">
                <span>触发积压会话条数</span>
                <span class="form-hint">${
                  isGateway
                    ? '全部仓库未整理会话总数达到该数量时触发（&ge; 1）'
                    : '当前仓库未整理会话达到该数量时触发（&ge; 1）'
                }</span>
              </label>
              <div class="form-control">
                <div class="form-inline">
                  <input
                    id="cfg-min-sessions"
                    type="number"
                    min="1"
                    step="1"
                    class="text-input input-narrow"
                    data-cfg-min-sessions
                    value="${this.draft.auto_consolidate.min_sessions}"
                  />
                  <span class="muted">条会话</span>
                </div>
                ${renderOverrideBadge(ovMinSessions)}
              </div>
            </div>

            <div class="form-row">
              <label class="form-label" for="cfg-max-hours">
                <span>最大整理间隔</span>
                <span class="form-hint">超过该时长且存在积压即触发；0 表示不按时间触发</span>
              </label>
              <div class="form-control">
                <div class="form-inline">
                  <input
                    id="cfg-max-hours"
                    type="number"
                    min="0"
                    step="1"
                    class="text-input input-narrow"
                    data-cfg-max-hours
                    value="${this.draft.auto_consolidate.max_hours}"
                  />
                  <span class="muted">小时</span>
                </div>
                ${renderOverrideBadge(ovMaxHours)}
              </div>
            </div>

            <div class="form-row">
              <label class="form-label" for="cfg-cooldown">
                <span>自动整理冷却时间</span>
                <span class="form-hint">两次自动触发之间的最小间隔（1–10080 分钟）</span>
              </label>
              <div class="form-control">
                <div class="form-inline">
                  <input
                    id="cfg-cooldown"
                    type="number"
                    min="1"
                    max="10080"
                    step="1"
                    class="text-input input-narrow"
                    data-cfg-cooldown
                    value="${this.draft.auto_consolidate.cooldown_minutes}"
                  />
                  <span class="muted">分钟</span>
                </div>
                ${renderOverrideBadge(ovCooldown)}
              </div>
            </div>

            <div class="form-row">
              <label class="form-label" for="cfg-min-idle">
                <span>会话最小空闲时长</span>
                <span class="form-hint">会话静默达到该时长后才允许提取（0–10080 分钟，0 表示不等待）</span>
              </label>
              <div class="form-control">
                <div class="form-inline">
                  <input
                    id="cfg-min-idle"
                    type="number"
                    min="0"
                    max="10080"
                    step="1"
                    class="text-input input-narrow"
                    data-cfg-min-idle
                    value="${this.draft.auto_consolidate.min_idle_minutes ?? 10}"
                  />
                  <span class="muted">分钟</span>
                </div>
                ${renderOverrideBadge(ovMinIdle)}
              </div>
            </div>

            <div class="form-row">
              <label class="form-label" for="cfg-max-fail">
                <span>单会话最大重试次数</span>
                <span class="form-hint">Phase 1 连续失败达到此次数后停止自动重试（1–100 次）</span>
              </label>
              <div class="form-control">
                <div class="form-inline">
                  <input
                    id="cfg-max-fail"
                    type="number"
                    min="1"
                    max="100"
                    step="1"
                    class="text-input input-narrow"
                    data-cfg-max-fail
                    value="${this.draft.auto_consolidate.max_fail_count ?? 3}"
                  />
                  <span class="muted">次</span>
                </div>
                ${renderOverrideBadge(ovMaxFail)}
              </div>
            </div>
          </section>

          <section class="config-section" id="cfg-card-p2">
            <div class="config-section-head">
              <h3 class="config-section-title">Phase 2 手册合并</h3>
              <span class="tag ${isGateway ? 'tag-accent' : 'tag-neutral'}">${isGateway ? '网关直连（自动与手动）' : '原生模型'}</span>
            </div>

            ${
              isGateway
                ? `
                  <div class="form-row">
                    <label class="form-label" for="cfg-p2-gw-model">
                      <span>Phase 2 网关模型（可选）</span>
                      <span class="form-hint">留空则跟随 Phase 1 网关模型（共享上方拉取的 /v1/models 列表）</span>
                    </label>
                    <div class="form-control">
                      <div class="form-inline">
                        <select id="cfg-p2-gw-model" class="select-input mono input-wide" data-cfg-p2-gw-model-select>
                          ${buildPhase2GwModelOptions()}
                        </select>
                        ${
                          this.draftPhase2GwModelCustom
                            ? `<input
                                type="text"
                                class="text-input mono input-med"
                                data-cfg-p2-gw-model-input
                                value="${escapeHtml(this.draft.phase2.gateway_model)}"
                                placeholder="输入 Phase 2 精确模型 ID"
                              />`
                            : ''
                        }
                      </div>
                      ${renderOverrideBadge(ovP2GwModel)}
                    </div>
                  </div>

                  <div class="form-row">
                    <label class="form-label" for="cfg-p2-gw-proto">
                      <span>Phase 2 接口协议</span>
                      <span class="form-hint">留空则跟随 Phase 1 协议（当前：${escapeHtml(this.draft.phase1.gateway_protocol)}）</span>
                    </label>
                    <div class="form-control">
                      <select id="cfg-p2-gw-proto" class="select-input input-wide" data-cfg-p2-gw-proto>
                        <option value="" ${!curP2GwProto ? 'selected' : ''}>跟随 Phase 1 (${escapeHtml(this.draft.phase1.gateway_protocol)})</option>
                        <option value="openai_responses" ${curP2GwProto === 'openai_responses' ? 'selected' : ''}>OpenAI Responses (/v1/responses)</option>
                        <option value="anthropic_messages" ${curP2GwProto === 'anthropic_messages' ? 'selected' : ''}>Anthropic Messages (/v1/messages)</option>
                        <option value="openai_chat" ${curP2GwProto === 'openai_chat' ? 'selected' : ''}>OpenAI Chat Completions (/v1/chat/completions)</option>
                      </select>
                      ${renderOverrideBadge(ovP2GwProto)}
                    </div>
                  </div>

                  <div class="form-row">
                    <label class="form-label">
                      <span>Phase 2 关闭思考</span>
                      <span class="form-hint">默认保持开启思考以保障手册归纳质量</span>
                    </label>
                    <div class="form-control">
                      <label class="switch">
                        <input type="checkbox" data-cfg-p2-no-think ${this.draft.phase2.disable_thinking ? 'checked' : ''} />
                        <span class="switch-track"></span>
                        <span>${this.draft.phase2.disable_thinking ? '已禁用思考' : '启用模型思考'}</span>
                      </label>
                      ${renderOverrideBadge(ovP2NoThink)}
                    </div>
                  </div>

                  <div class="form-row">
                    <label class="form-label" for="cfg-p2-effort">
                      <span>Phase 2 推理强度</span>
                      <span class="form-hint">传递给 /v1/responses 的 reasoning.effort 参数</span>
                    </label>
                    <div class="form-control">
                      <select id="cfg-p2-effort" class="select-input input-narrow" data-cfg-p2-effort>
                        <option value="low" ${this.draft.phase2.reasoning_effort === 'low' ? 'selected' : ''}>low</option>
                        <option value="medium" ${this.draft.phase2.reasoning_effort === 'medium' ? 'selected' : ''}>medium</option>
                        <option value="high" ${this.draft.phase2.reasoning_effort === 'high' ? 'selected' : ''}>high</option>
                      </select>
                      ${renderOverrideBadge(ovP2Effort)}
                    </div>
                  </div>

                  <div class="form-row">
                    <label class="form-label" for="cfg-manual-model">
                      <span>手动兜底原生模型</span>
                      <span class="form-hint">仅在手动 /consolidate-memory 且网关降级时生效</span>
                    </label>
                    <div class="form-control">
                      <div class="form-inline">
                        <select id="cfg-manual-model" class="select-input input-med" data-cfg-manual-select>
                          ${buildModelOptions(this.draft.manual_consolidate.model, this.draftManualCustom)}
                        </select>
                        ${
                          this.draftManualCustom
                            ? `<input
                                type="text"
                                class="text-input input-med"
                                data-cfg-manual-custom
                                value="${escapeHtml(this.draft.manual_consolidate.model)}"
                                placeholder="输入自定义模型名称"
                              />`
                            : ''
                        }
                      </div>
                      ${renderOverrideBadge(ovManualModel)}
                    </div>
                  </div>
                `
                : `
                  <div class="form-row">
                    <label class="form-label" for="cfg-manual-model">
                      <span>手动整理 Phase 2 合并模型</span>
                      <span class="form-hint">执行 /consolidate-memory 的原生合并模型</span>
                    </label>
                    <div class="form-control">
                      <div class="form-inline">
                        <select id="cfg-manual-model" class="select-input input-med" data-cfg-manual-select>
                          ${buildModelOptions(this.draft.manual_consolidate.model, this.draftManualCustom)}
                        </select>
                        ${
                          this.draftManualCustom
                            ? `<input
                                type="text"
                                class="text-input input-med"
                                data-cfg-manual-custom
                                value="${escapeHtml(this.draft.manual_consolidate.model)}"
                                placeholder="输入自定义模型名称"
                              />`
                            : ''
                        }
                      </div>
                      ${renderOverrideBadge(ovManualModel)}
                    </div>
                  </div>
                  <div class="muted">
                    在 Phase 1 中切换为「连接网关直调 API」后，可单独配置 Phase 2 网关模型、思考开关与推理强度。
                  </div>
                `
            }
          </section>

          <section class="config-section" id="cfg-card-external">
            <div class="config-section-head">
              <h3 class="config-section-title">外部会话源（持续自动纳管）</h3>
              <span class="tag ${extEnabledCount > 0 ? 'tag-jade' : 'tag-neutral'}">已启用 ${extEnabledCount} / 3</span>
            </div>
            <div class="muted" style="margin-bottom:10px;">
              开启后，常规 <span class="mono">SessionStart</span> 积压统计与 <span class="mono">consolidate auto</span> 将自动增量纳管对应工具的新会话；即使保持关闭，仍可随时在「会话导入」页签或 <span class="mono">agy-memory import</span> 手动按需导入。所有外部目录均为严格只读。
            </div>

            <div class="form-row">
              <label class="form-label">
                <span>Claude Code</span>
                <span class="form-hint">默认读取 <span class="mono">~/.claude/projects</span>（跳过 subagents/ 与 sidechain）</span>
              </label>
              <div class="form-control">
                <label class="switch">
                  <input type="checkbox" data-cfg-ext-claude-enabled ${extCfg.claude_code.enabled ? 'checked' : ''} />
                  <span class="switch-track"></span>
                  <span>${extCfg.claude_code.enabled ? '持续自动纳管' : '仅手动导入'}</span>
                </label>
                ${renderOverrideBadge(ovExtClaude)}
                <input
                  type="text"
                  class="text-input mono input-wide"
                  style="margin-top:6px;"
                  data-cfg-ext-claude-roots
                  value="${escapeHtml(extCfg.claude_code.roots.join(', '))}"
                  placeholder="自定义目录（留空使用默认 ~/.claude/projects，多个用逗号分隔）"
                />
              </div>
            </div>

            <div class="form-row">
              <label class="form-label">
                <span>DSH / dsh-tui</span>
                <span class="form-hint">默认读取 <span class="mono">~/.dsh/sessions</span>（支持 v4/旧版多帧 .zstd，自动跳过 subagent 与 dsh-tui 迁移副本）</span>
              </label>
              <div class="form-control">
                <label class="switch">
                  <input type="checkbox" data-cfg-ext-dsh-enabled ${extCfg.dsh.enabled ? 'checked' : ''} />
                  <span class="switch-track"></span>
                  <span>${extCfg.dsh.enabled ? '持续自动纳管' : '仅手动导入'}</span>
                </label>
                ${renderOverrideBadge(ovExtDsh)}
                <input
                  type="text"
                  class="text-input mono input-wide"
                  style="margin-top:6px;"
                  data-cfg-ext-dsh-roots
                  value="${escapeHtml(extCfg.dsh.roots.join(', '))}"
                  placeholder="自定义目录（留空使用 $DSH_TUI_SESSION_ROOT / ~/.dsh/sessions）"
                />
              </div>
            </div>

            <div class="form-row">
              <label class="form-label">
                <span>Codex</span>
                <span class="form-hint">默认读取 <span class="mono">~/.codex/sessions</span>（支持 .jsonl 与 .jsonl.zst，跳过 subagent）</span>
              </label>
              <div class="form-control">
                <div class="form-inline" style="gap:16px;">
                  <label class="switch">
                    <input type="checkbox" data-cfg-ext-codex-enabled ${extCfg.codex.enabled ? 'checked' : ''} />
                    <span class="switch-track"></span>
                    <span>${extCfg.codex.enabled ? '持续自动纳管' : '仅手动导入'}</span>
                  </label>
                  <label class="switch">
                    <input type="checkbox" data-cfg-ext-codex-archived ${extCfg.codex.include_archived ? 'checked' : ''} />
                    <span class="switch-track"></span>
                    <span>包含 archived_sessions</span>
                  </label>
                </div>
                ${renderOverrideBadge(ovExtCodex)}
                ${renderOverrideBadge(ovExtCodexArchived)}
                <input
                  type="text"
                  class="text-input mono input-wide"
                  style="margin-top:6px;"
                  data-cfg-ext-codex-roots
                  value="${escapeHtml(extCfg.codex.roots.join(', '))}"
                  placeholder="自定义目录（留空使用 $CODEX_HOME/sessions / ~/.codex/sessions）"
                />
              </div>
            </div>
          </section>

          <section class="config-section" id="cfg-card-update">
            <div class="config-section-head">
              <h3 class="config-section-title">版本与自动更新</h3>
            </div>

            <div class="form-row">
              <label class="form-label">
                <span>后台自动检查并更新</span>
                <span class="form-hint">SessionStart 按冷却周期静默拉取 GitHub Releases 并自动校验与回滚</span>
              </label>
              <div class="form-control">
                <label class="switch">
                  <input type="checkbox" data-cfg-update-enabled ${this.draft.update.auto_enabled ? 'checked' : ''} />
                  <span class="switch-track"></span>
                  <span>${this.draft.update.auto_enabled ? '已开启' : '仅手动检查'}</span>
                </label>
                ${renderOverrideBadge(ovUpdateEnabled)}
              </div>
            </div>

            <div class="form-row">
              <label class="form-label" for="cfg-update-channel">
                <span>发布渠道</span>
                <span class="form-hint">Stable 仅稳定版；Beta 包含预发布版本</span>
              </label>
              <div class="form-control">
                <select id="cfg-update-channel" class="select-input input-med" data-cfg-update-channel>
                  <option value="stable" ${this.draft.update.channel === 'stable' ? 'selected' : ''}>Stable (稳定版)</option>
                  <option value="beta" ${this.draft.update.channel === 'beta' ? 'selected' : ''}>Beta (含预发布)</option>
                </select>
                ${renderOverrideBadge(ovUpdateChannel)}
              </div>
            </div>

            <div class="form-row">
              <label class="form-label" for="cfg-update-interval">
                <span>后台检查间隔</span>
                <span class="form-hint">控制自动检查冷却时间（&ge; 1 小时）</span>
              </label>
              <div class="form-control">
                <div class="form-inline">
                  <input
                    id="cfg-update-interval"
                    type="number"
                    min="1"
                    step="1"
                    class="text-input input-narrow"
                    data-cfg-update-interval
                    value="${this.draft.update.check_interval_hours}"
                  />
                  <span class="muted">小时</span>
                </div>
              </div>
            </div>

            ${this.renderUpdateStatus(vm)}
          </section>

          <footer class="config-dock ${dirty ? 'is-dirty' : ''}" data-cfg-dock>
            <span class="config-dock-status" data-cfg-dirty-text>
              ${dirty ? '存在未保存的更改' : '已与磁盘配置同步'}
            </span>
            <div class="row-actions">
              <button type="button" class="btn" data-cfg-reset ${vm.saving ? 'disabled' : ''}>恢复默认</button>
              <button type="button" class="btn btn-primary" data-cfg-save ${vm.saving ? 'disabled' : ''}>
                ${vm.saving ? '正在保存…' : '保存配置'}
              </button>
            </div>
          </footer>
        </div>
      </div>
    `;

    this.bindEvents(presets);
  }

  private renderUpdateStatus(vm: ConfigViewModel): string {
    const chk = vm.updateCheck;
    const rt = vm.data?.runtime;
    const stale = Boolean(rt?.binary_stale);
    const busy = vm.checkingUpdate || vm.updatingTarget !== null || vm.restarting;
    const agy = chk?.agy_memory;
    const eng = chk?.engram;

    const staleBanner = stale
      ? `<div class="banner banner-warning">
          ${ICONS.warning}
          <span>检测到磁盘上的 <span class="mono">agy-memory</span> 二进制已更新（${escapeHtml(
            rt?.stale_reason === 'deleted' ? '旧二进制已替换' : 'inode 已变更',
          )}）。点击「重启后端服务」可原地热切换并保留 stdio 连接；若界面或工具列表变更，请重开面板。</span>
        </div>`
      : '';

    const runtimeLine = rt
      ? `<div class="runtime-row" title="${escapeHtml(rt.binary_path || '')}">
          <span>当前运行后端</span>
          <span class="mono">v${escapeHtml(rt.running_version)}</span>
          ${
            stale
              ? '<span class="tag tag-brass">待重启切换</span>'
              : '<span class="tag tag-jade">与磁盘同步</span>'
          }
        </div>`
      : '';

    const summaryRows = chk
      ? `
        <div class="meta-grid">
          <div class="meta-item">
            <span class="meta-key">agy-memory 版本</span>
            <span class="meta-val mono">
              v${escapeHtml(agy?.current_version || '?')}
              ${
                agy?.update_available
                  ? `（可升至 <strong>${escapeHtml(agy.latest_tag || agy.latest_version || '')}</strong>）`
                  : agy?.error
                    ? '（检查失败）'
                    : '（已是最新）'
              }
            </span>
          </div>
          <div class="meta-item">
            <span class="meta-key">engram 依赖版本</span>
            <span class="meta-val mono">
              ${eng?.current_version ? `v${escapeHtml(eng.current_version)}` : '未检测到'}
              ${
                eng?.update_available
                  ? `（可升至 <strong>${escapeHtml(eng.latest_tag || eng.latest_version || '')}</strong>）`
                  : eng?.error
                    ? '（检查失败）'
                    : eng
                      ? '（已是最新）'
                      : ''
              }
            </span>
          </div>
          <div class="meta-item meta-item-full">
            <span class="meta-key">上次检查时间</span>
            <span class="meta-val">${escapeHtml(formatLocalTime(chk.checked_at, true))}</span>
          </div>
          ${
            agy?.error
              ? `<div class="meta-item meta-item-full"><span class="meta-key">agy-memory 错误</span><span class="meta-val meta-val-wrap text-danger">${escapeHtml(
                  agy.error,
                )}</span></div>`
              : ''
          }
          ${
            eng?.error
              ? `<div class="meta-item meta-item-full"><span class="meta-key">engram 错误</span><span class="meta-val meta-val-wrap text-danger">${escapeHtml(
                  eng.error,
                )}</span></div>`
              : ''
          }
          ${
            agy?.release_notes
              ? `<div class="meta-item meta-item-full"><span class="meta-key">更新说明</span><span class="meta-val meta-val-wrap">${escapeHtml(
                  agy.release_notes,
                )}</span></div>`
              : ''
          }
        </div>
      `
      : `<div class="muted">点击「检查更新」查询 sunstrikes/agy-memory 与 engram 最新 GitHub Release。</div>`;

    const persistedErr =
      !vm.updateFeedback &&
      chk?.last_error &&
      (chk.last_status === 'permission_denied' ||
        chk.last_status === 'update_failed' ||
        chk.last_status === 'background_failed')
        ? chk.last_error
        : null;

    const feedbackBanner = vm.updateFeedback
      ? `<div class="banner ${vm.updateFeedback.ok ? 'banner-info' : 'banner-danger'} update-feedback">
          ${vm.updateFeedback.ok ? ICONS.check : ICONS.warning}
          <div class="update-feedback-body">${escapeHtml(vm.updateFeedback.message)}</div>
        </div>`
      : persistedErr
        ? `<div class="banner banner-danger update-feedback">
            ${ICONS.warning}
            <div class="update-feedback-body">${escapeHtml(persistedErr)}</div>
          </div>`
        : '';

    return `
      <div class="update-panel">
        ${staleBanner}
        ${runtimeLine}
        <div class="form-inline">
          <button type="button" class="btn" data-upd-check ${busy ? 'disabled' : ''}>
            ${vm.checkingUpdate ? '正在检查…' : '检查更新'}
          </button>
          <button type="button" class="btn ${stale ? '' : 'btn-primary'}" data-upd-apply-agy ${busy ? 'disabled' : ''}>
            ${vm.updatingTarget === 'agy_memory' ? '正在更新…' : '更新 agy-memory'}
          </button>
          <button type="button" class="btn" data-upd-apply-engram ${busy ? 'disabled' : ''}>
            ${vm.updatingTarget === 'engram' ? '正在更新…' : '更新 engram'}
          </button>
          <button type="button" class="btn ${stale ? 'btn-primary' : ''}" data-upd-restart ${busy ? 'disabled' : ''} title="原地 exec() 热重启 mcp-ui 后端进程，保留 stdio 连接">
            ${vm.restarting ? '正在重启…' : '重启后端服务'}
          </button>
        </div>
        ${feedbackBanner}
        ${summaryRows}
      </div>
    `;
  }

  private bindEvents(presets: string[]): void {
    if (!this.container) return;

    const jumpMap: Record<string, string> = {
      p1: '#cfg-card-p1',
      auto: '#cfg-card-auto',
      p2: '#cfg-card-p2',
      external: '#cfg-card-external',
      update: '#cfg-card-update',
    };
    this.container.querySelectorAll<HTMLButtonElement>('[data-cfg-jump]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const key = (btn.dataset.cfgJump ?? '') as 'p1' | 'auto' | 'p2' | 'external' | 'update';
        const target = jumpMap[key];
        if (target) {
          this.activeNavKey = key;
          this.container?.querySelectorAll<HTMLButtonElement>('.config-nav-btn').forEach((navBtn) => {
            navBtn.classList.toggle('active', navBtn.dataset.cfgJump === key);
          });
          this.container?.querySelector(target)?.scrollIntoView({ behavior: 'smooth', block: 'start' });
        }
      });
    });

    this.container.querySelector<HTMLSelectElement>('[data-cfg-p1-backend]')?.addEventListener('change', (e) => {
      const val = (e.target as HTMLSelectElement).value;
      this.draft.phase1.backend = val === 'gateway' ? ('gateway' as Phase1Backend) : ('native' as Phase1Backend);
      this.validationError = null;
      this.render();
    });

    this.container.querySelector<HTMLSelectElement>('[data-cfg-p1-native-select]')?.addEventListener('change', (e) => {
      const val = (e.target as HTMLSelectElement).value;
      if (val === CUSTOM_SENTINEL) {
        this.draftPhase1NativeCustom = true;
      } else {
        this.draftPhase1NativeCustom = false;
        this.draft.phase1.native_model = val;
      }
      this.validationError = null;
      this.render();
      if (this.draftPhase1NativeCustom) {
        this.container?.querySelector<HTMLInputElement>('[data-cfg-p1-native-custom]')?.focus();
      }
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-p1-native-custom]')?.addEventListener('input', (e) => {
      this.draft.phase1.native_model = (e.target as HTMLInputElement).value;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-p1-gw-url]')?.addEventListener('input', (e) => {
      this.draft.phase1.gateway_url = (e.target as HTMLInputElement).value;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-p1-gw-key-env]')?.addEventListener('input', (e) => {
      this.draft.phase1.gateway_api_key_env = (e.target as HTMLInputElement).value;
      this.syncDirtyText();
    });

    this.container.querySelector('[data-cfg-gw-fetch]')?.addEventListener('click', () => {
      const gwUrl = this.draft.phase1.gateway_url.trim();
      const keyEnv = this.draft.phase1.gateway_api_key_env.trim();
      if (!gwUrl || (!gwUrl.startsWith('http://') && !gwUrl.startsWith('https://'))) {
        this.validationError = '网关地址必须以 http:// 或 https:// 开头。';
        this.render();
        return;
      }
      if (keyEnv && !ENV_VAR_RE.test(keyEnv)) {
        this.validationError = 'API Key 环境变量名只能包含字母、数字和下划线（请勿直接粘贴明文密钥）。';
        this.render();
        return;
      }
      this.validationError = null;
      this.draftGatewayModelCustom = false;
      void this.callbacks.onFetchGatewayModels(gwUrl, keyEnv);
    });

    this.container.querySelector<HTMLSelectElement>('[data-cfg-p1-gw-model-select]')?.addEventListener('change', (e) => {
      const val = (e.target as HTMLSelectElement).value;
      if (val === CUSTOM_SENTINEL) {
        this.draftGatewayModelCustom = true;
      } else {
        this.draftGatewayModelCustom = false;
        this.draft.phase1.gateway_model = val;
      }
      this.validationError = null;
      this.render();
      if (this.draftGatewayModelCustom) {
        this.container?.querySelector<HTMLInputElement>('[data-cfg-p1-gw-model-input]')?.focus();
      }
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-p1-gw-model-input]')?.addEventListener('input', (e) => {
      this.draft.phase1.gateway_model = (e.target as HTMLInputElement).value;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLSelectElement>('[data-cfg-p1-gw-proto]')?.addEventListener('change', (e) => {
      const val = (e.target as HTMLSelectElement).value as Phase1GatewayProtocol;
      this.draft.phase1.gateway_protocol = val;
      this.render();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-p1-no-think]')?.addEventListener('change', (e) => {
      this.draft.phase1.disable_thinking = (e.target as HTMLInputElement).checked;
      this.render();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-p1-concurrency]')?.addEventListener('input', (e) => {
      const num = Number((e.target as HTMLInputElement).value);
      this.draft.phase1.concurrency = Number.isFinite(num) ? Math.trunc(num) : 0;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-p1-fallback]')?.addEventListener('change', (e) => {
      this.draft.phase1.fallback_to_native = (e.target as HTMLInputElement).checked;
      this.render();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-enabled]')?.addEventListener('change', (e) => {
      this.draft.auto_consolidate.enabled = (e.target as HTMLInputElement).checked;
      this.validationError = null;
      this.render();
    });

    this.container.querySelector<HTMLSelectElement>('[data-cfg-auto-select]')?.addEventListener('change', (e) => {
      const val = (e.target as HTMLSelectElement).value;
      if (val === CUSTOM_SENTINEL) {
        this.draftAutoCustom = true;
      } else {
        this.draftAutoCustom = false;
        this.draft.auto_consolidate.model = val;
      }
      this.validationError = null;
      this.render();
      if (this.draftAutoCustom) {
        this.container?.querySelector<HTMLInputElement>('[data-cfg-auto-custom]')?.focus();
      }
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-auto-custom]')?.addEventListener('input', (e) => {
      this.draft.auto_consolidate.model = (e.target as HTMLInputElement).value;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLSelectElement>('[data-cfg-manual-select]')?.addEventListener('change', (e) => {
      const val = (e.target as HTMLSelectElement).value;
      if (val === CUSTOM_SENTINEL) {
        this.draftManualCustom = true;
      } else {
        this.draftManualCustom = false;
        this.draft.manual_consolidate.model = val;
      }
      this.validationError = null;
      this.render();
      if (this.draftManualCustom) {
        this.container?.querySelector<HTMLInputElement>('[data-cfg-manual-custom]')?.focus();
      }
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-manual-custom]')?.addEventListener('input', (e) => {
      this.draft.manual_consolidate.model = (e.target as HTMLInputElement).value;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-min-sessions]')?.addEventListener('input', (e) => {
      const num = Number((e.target as HTMLInputElement).value);
      this.draft.auto_consolidate.min_sessions = Number.isFinite(num) ? Math.trunc(num) : 0;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-max-hours]')?.addEventListener('input', (e) => {
      const num = Number((e.target as HTMLInputElement).value);
      this.draft.auto_consolidate.max_hours = Number.isFinite(num) ? Math.trunc(num) : -1;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-cooldown]')?.addEventListener('input', (e) => {
      const num = Number((e.target as HTMLInputElement).value);
      this.draft.auto_consolidate.cooldown_minutes = Number.isFinite(num) ? Math.trunc(num) : 0;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-min-idle]')?.addEventListener('input', (e) => {
      const raw = (e.target as HTMLInputElement).value;
      const num = raw.trim() === '' ? -1 : Number(raw);
      this.draft.auto_consolidate.min_idle_minutes = Number.isFinite(num) ? Math.trunc(num) : -1;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-max-fail]')?.addEventListener('input', (e) => {
      const raw = (e.target as HTMLInputElement).value;
      const num = raw.trim() === '' ? 0 : Number(raw);
      this.draft.auto_consolidate.max_fail_count = Number.isFinite(num) ? Math.trunc(num) : 0;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLSelectElement>('[data-cfg-p2-gw-model-select]')?.addEventListener('change', (e) => {
      const val = (e.target as HTMLSelectElement).value;
      if (val === CUSTOM_SENTINEL) {
        this.draftPhase2GwModelCustom = true;
      } else {
        this.draftPhase2GwModelCustom = false;
        this.draft.phase2.gateway_model = val;
        if (!this.phase2ProtoExplicit) {
          if (val === '') {
            this.draft.phase2.gateway_protocol = '';
          } else {
            const matched = this.lastVm?.gatewayProbe?.models.find((m) => m.id === val);
            if (matched?.suggested_protocol) {
              this.draft.phase2.gateway_protocol = matched.suggested_protocol;
            }
          }
        }
      }
      this.validationError = null;
      this.render();
      if (this.draftPhase2GwModelCustom) {
        this.container?.querySelector<HTMLInputElement>('[data-cfg-p2-gw-model-input]')?.focus();
      }
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-p2-gw-model-input]')?.addEventListener('input', (e) => {
      this.draft.phase2.gateway_model = (e.target as HTMLInputElement).value;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLSelectElement>('[data-cfg-p2-gw-proto]')?.addEventListener('change', (e) => {
      const val = (e.target as HTMLSelectElement).value as Phase1GatewayProtocol | '';
      this.draft.phase2.gateway_protocol = val;
      this.phase2ProtoExplicit = true;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-p2-no-think]')?.addEventListener('change', (e) => {
      this.draft.phase2.disable_thinking = (e.target as HTMLInputElement).checked;
      this.render();
    });

    this.container.querySelector<HTMLSelectElement>('[data-cfg-p2-effort]')?.addEventListener('change', (e) => {
      this.draft.phase2.reasoning_effort = (e.target as HTMLSelectElement).value as Phase2ReasoningEffort;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-ext-claude-enabled]')?.addEventListener('change', (e) => {
      const ext = normalizeExternalSources(this.draft.external_sources);
      ext.claude_code.enabled = (e.target as HTMLInputElement).checked;
      this.draft.external_sources = ext;
      this.render();
    });
    this.container.querySelector<HTMLInputElement>('[data-cfg-ext-claude-roots]')?.addEventListener('input', (e) => {
      const ext = normalizeExternalSources(this.draft.external_sources);
      ext.claude_code.roots = parseRootsInput((e.target as HTMLInputElement).value);
      this.draft.external_sources = ext;
      this.syncDirtyText();
    });
    this.container.querySelector<HTMLInputElement>('[data-cfg-ext-dsh-enabled]')?.addEventListener('change', (e) => {
      const ext = normalizeExternalSources(this.draft.external_sources);
      ext.dsh.enabled = (e.target as HTMLInputElement).checked;
      this.draft.external_sources = ext;
      this.render();
    });
    this.container.querySelector<HTMLInputElement>('[data-cfg-ext-dsh-roots]')?.addEventListener('input', (e) => {
      const ext = normalizeExternalSources(this.draft.external_sources);
      ext.dsh.roots = parseRootsInput((e.target as HTMLInputElement).value);
      this.draft.external_sources = ext;
      this.syncDirtyText();
    });
    this.container.querySelector<HTMLInputElement>('[data-cfg-ext-codex-enabled]')?.addEventListener('change', (e) => {
      const ext = normalizeExternalSources(this.draft.external_sources);
      ext.codex.enabled = (e.target as HTMLInputElement).checked;
      this.draft.external_sources = ext;
      this.render();
    });
    this.container.querySelector<HTMLInputElement>('[data-cfg-ext-codex-archived]')?.addEventListener('change', (e) => {
      const ext = normalizeExternalSources(this.draft.external_sources);
      ext.codex.include_archived = (e.target as HTMLInputElement).checked;
      this.draft.external_sources = ext;
      this.render();
    });
    this.container.querySelector<HTMLInputElement>('[data-cfg-ext-codex-roots]')?.addEventListener('input', (e) => {
      const ext = normalizeExternalSources(this.draft.external_sources);
      ext.codex.roots = parseRootsInput((e.target as HTMLInputElement).value);
      this.draft.external_sources = ext;
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-update-enabled]')?.addEventListener('change', (e) => {
      this.draft.update.auto_enabled = (e.target as HTMLInputElement).checked;
      this.validationError = null;
      this.render();
    });

    this.container.querySelector<HTMLSelectElement>('[data-cfg-update-channel]')?.addEventListener('change', (e) => {
      const val = (e.target as HTMLSelectElement).value;
      this.draft.update.channel = val === 'beta' ? 'beta' : 'stable';
      this.syncDirtyText();
    });

    this.container.querySelector<HTMLInputElement>('[data-cfg-update-interval]')?.addEventListener('input', (e) => {
      const num = Number((e.target as HTMLInputElement).value);
      this.draft.update.check_interval_hours = Number.isFinite(num) ? Math.trunc(num) : 0;
      this.syncDirtyText();
    });

    this.container.querySelector('[data-upd-check]')?.addEventListener('click', () => {
      void this.callbacks.onCheckUpdate(this.draft.update.channel);
    });
    this.container.querySelector('[data-upd-apply-agy]')?.addEventListener('click', () => {
      void this.callbacks.onApplyUpdate('agy_memory', this.draft.update.channel);
    });
    this.container.querySelector('[data-upd-apply-engram]')?.addEventListener('click', () => {
      void this.callbacks.onApplyUpdate('engram', this.draft.update.channel);
    });
    this.container.querySelector('[data-upd-restart]')?.addEventListener('click', () => {
      void this.callbacks.onRestartServer();
    });

    this.container.querySelector('[data-cfg-reset]')?.addEventListener('click', () => {
      this.draft = cloneConfig(DEFAULT_CONFIG);
      this.draftAutoCustom = !presets.includes(this.draft.auto_consolidate.model);
      this.draftManualCustom = !presets.includes(this.draft.manual_consolidate.model);
      this.draftPhase1NativeCustom = !presets.includes(this.draft.phase1.native_model);
      this.draftGatewayModelCustom = false;
      this.draftPhase2GwModelCustom = false;
      this.phase2ProtoExplicit = false;
      this.validationError = null;
      this.render();
      this.callbacks.onResetDefaults?.();
    });

    this.container.querySelector('[data-cfg-save]')?.addEventListener('click', () => {
      const isGateway = this.draft.phase1.backend === 'gateway';
      const autoModel = this.draft.auto_consolidate.model.trim() || (isGateway ? DEFAULT_CONFIG.auto_consolidate.model : '');
      const manualModel = this.draft.manual_consolidate.model.trim() || (isGateway ? DEFAULT_CONFIG.manual_consolidate.model : '');
      const p1NativeModel = this.draft.phase1.native_model.trim() || (isGateway ? DEFAULT_CONFIG.phase1.native_model : '');
      const p1GwUrl = this.draft.phase1.gateway_url.trim();
      const p1GwModel = this.draft.phase1.gateway_model.trim();
      const p1GwKeyEnv = this.draft.phase1.gateway_api_key_env.trim();
      if (!isGateway && !autoModel) {
        this.validationError = '后台自动整理模型不能为空。';
        this.render();
        return;
      }
      if (!manualModel) {
        this.validationError = '手动整理 Phase 2 模型不能为空。';
        this.render();
        return;
      }
      if (!isGateway && !p1NativeModel) {
        this.validationError = 'Phase 1 原生模型不能为空。';
        this.render();
        return;
      }
      if (this.draft.phase1.backend === 'gateway') {
        if (!p1GwUrl || (!p1GwUrl.startsWith('http://') && !p1GwUrl.startsWith('https://'))) {
          this.validationError = '网关模式下，网关地址必须以 http:// 或 https:// 开头。';
          this.render();
          return;
        }
        if (!p1GwModel) {
          this.validationError = '网关模式下请先点击「连接并获取模型」并选择要使用的精确模型 ID。';
          this.render();
          return;
        }
      }
      if (p1GwKeyEnv && !ENV_VAR_RE.test(p1GwKeyEnv)) {
        this.validationError = 'API Key 环境变量名只能包含字母、数字和下划线（请勿粘贴明文密钥）。';
        this.render();
        return;
      }
      if (!Number.isInteger(this.draft.phase1.concurrency) || this.draft.phase1.concurrency < 1 || this.draft.phase1.concurrency > 8) {
        this.validationError = '并发提取数必须为 1 到 8 之间的整数。';
        this.render();
        return;
      }
      if (!Number.isInteger(this.draft.auto_consolidate.min_sessions) || this.draft.auto_consolidate.min_sessions < 1) {
        this.validationError = '触发积压会话条数必须为不小于 1 的整数。';
        this.render();
        return;
      }
      if (!Number.isInteger(this.draft.auto_consolidate.max_hours) || this.draft.auto_consolidate.max_hours < 0) {
        this.validationError = '最大整理间隔必须为不小于 0 的整数。';
        this.render();
        return;
      }
      if (
        !Number.isInteger(this.draft.auto_consolidate.cooldown_minutes) ||
        this.draft.auto_consolidate.cooldown_minutes < 1 ||
        this.draft.auto_consolidate.cooldown_minutes > 10080
      ) {
        this.validationError = '自动整理冷却时间必须为 1 到 10080 之间的整数。';
        this.render();
        return;
      }
      const minIdleMinutes = this.draft.auto_consolidate.min_idle_minutes ?? 10;
      if (!Number.isInteger(minIdleMinutes) || minIdleMinutes < 0 || minIdleMinutes > 10080) {
        this.validationError = '会话最小空闲时长必须为 0 到 10080 之间的整数。';
        this.render();
        return;
      }
      const maxFailCount = this.draft.auto_consolidate.max_fail_count ?? 3;
      if (!Number.isInteger(maxFailCount) || maxFailCount < 1 || maxFailCount > 100) {
        this.validationError = '单会话最大重试次数必须为 1 到 100 之间的整数。';
        this.render();
        return;
      }
      if (!Number.isInteger(this.draft.update.check_interval_hours) || this.draft.update.check_interval_hours < 1) {
        this.validationError = '后台检查间隔必须为不小于 1 的整数。';
        this.render();
        return;
      }
      this.validationError = null;
      void this.callbacks.onSave({
        auto_consolidate: {
          enabled: this.draft.auto_consolidate.enabled,
          model: autoModel,
          min_sessions: this.draft.auto_consolidate.min_sessions,
          max_hours: this.draft.auto_consolidate.max_hours,
          cooldown_minutes: this.draft.auto_consolidate.cooldown_minutes,
          min_idle_minutes: minIdleMinutes,
          max_fail_count: maxFailCount,
        },
        manual_consolidate: {
          model: manualModel,
        },
        phase1: {
          backend: this.draft.phase1.backend,
          native_model: p1NativeModel,
          gateway_url: p1GwUrl || DEFAULT_CONFIG.phase1.gateway_url,
          gateway_model: p1GwModel,
          gateway_protocol: this.draft.phase1.gateway_protocol,
          gateway_api_key_env: p1GwKeyEnv,
          disable_thinking: this.draft.phase1.disable_thinking,
          concurrency: this.draft.phase1.concurrency,
          fallback_to_native: this.draft.phase1.fallback_to_native,
        },
        phase2: {
          gateway_model: this.draft.phase2.gateway_model.trim(),
          gateway_protocol: this.draft.phase2.gateway_protocol ?? '',
          disable_thinking: this.draft.phase2.disable_thinking,
          reasoning_effort: this.draft.phase2.reasoning_effort,
        },
        update: {
          auto_enabled: this.draft.update.auto_enabled,
          channel: this.draft.update.channel,
          check_interval_hours: this.draft.update.check_interval_hours,
        },
        external_sources: normalizeExternalSources(this.draft.external_sources),
      });
    });
  }

  private syncDirtyText(): void {
    const serverCfg = this.lastVm?.data?.config;
    const dockEl = this.container?.querySelector<HTMLElement>('[data-cfg-dock]');
    const dirtySpan = this.container?.querySelector<HTMLSpanElement>('[data-cfg-dirty-text]');
    if (serverCfg && dirtySpan) {
      const dirty = !configsEqual(this.draft, serverCfg);
      dirtySpan.textContent = dirty ? '存在未保存的更改' : '已与磁盘配置同步';
      dockEl?.classList.toggle('is-dirty', dirty);
    }
    const p1El = this.container?.querySelector<HTMLSpanElement>('[data-cfg-auto-p1-model]');
    const p2El = this.container?.querySelector<HTMLSpanElement>('[data-cfg-auto-p2-model]');
    const p2FollowEl = this.container?.querySelector<HTMLSpanElement>('[data-cfg-auto-p2-follow]');
    const p1Id = this.draft.phase1.gateway_model.trim();
    const p2Id = this.draft.phase2.gateway_model.trim();
    if (p1El) p1El.textContent = p1Id || '未选择';
    if (p2El) p2El.textContent = p2Id || p1Id || '未选择';
    if (p2FollowEl) p2FollowEl.textContent = p2Id ? '' : '（跟随 Phase 1）';
  }
}
