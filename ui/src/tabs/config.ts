import {
  DEFAULT_CONFIG,
  type ConfigData,
  type ConfigResponse,
  type EnvOverrideInfo,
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
  checkingUpdate: boolean;
  updatingTarget: 'agy_memory' | 'engram' | null;
  restarting: boolean;
}

const CUSTOM_SENTINEL = '__custom__';
const ENV_VAR_RE = /^[A-Za-z_][A-Za-z0-9_]*$/;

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
    au.check_interval_hours === bu.check_interval_hours
  );
}

function formatGatewayModelLabel(m: GatewayModelInfo): string {
  const parts: string[] = [];
  if (m.display_name && m.display_name !== m.id) {
    parts.push(`${m.display_name} [${m.id}]`);
  } else {
    parts.push(m.id);
  }
  const meta: string[] = [];
  if (m.ratio) meta.push(m.ratio);
  if (m.context_window) meta.push(`${Math.round(m.context_window / 1000)}k ctx`);
  meta.push(m.suggested_protocol);
  return `${parts[0]} (${meta.join(' · ')})`;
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
        <div class="panel"><div class="empty-state"><div class="empty-title">正在读取配置…</div></div></div>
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
      let html = `<option value="" ${placeholderSelected ? 'selected' : ''}>— 请选择网关精确模型 ID —</option>`;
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
      <div class="config-wrap">
        <div class="banner banner-info" style="margin-bottom:0;">
          <span>配置将原子写入 <span class="mono">${escapeHtml(
            data.config_path,
          )}</span>，并于下次 SessionStart 与 /consolidate-memory 立即生效，无需重启 Antigravity。</span>
        </div>

        ${
          overrideCount > 0
            ? `<div class="banner banner-warning" style="margin-bottom:0;">
                ${ICONS.warning}
                <span>检测到 <strong>${overrideCount}</strong> 项环境变量正在覆盖配置文件（优先级：环境变量 &gt; config.json &gt; 默认值）。修改下方表单仍可保存至配置文件，但运行时将以环境变量为准。</span>
              </div>`
            : ''
        }

        ${
          this.validationError
            ? `<div class="banner banner-danger" style="margin-bottom:0;">${ICONS.warning}<span>${escapeHtml(
                this.validationError,
              )}</span></div>`
            : ''
        }

        <div class="config-card" id="cfg-card-p1">
          <h3 class="config-section-title">
            <span>Phase 1 记忆提取引擎</span>
            <span class="badge ${isGateway ? 'badge-info' : 'badge-neutral'}">${isGateway ? '网关直连' : '原生剥离代理'}</span>
          </h3>

          <div class="form-row">
            <label class="form-label" for="cfg-p1-backend">
              <span>提取方式</span>
              <span class="form-hint">选择使用 Antigravity 原生 Gemini 模型，或连接本地/外部网关直调 API</span>
            </label>
            <div class="form-control">
              <select id="cfg-p1-backend" class="select-input" data-cfg-p1-backend style="min-width: 280px;">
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
                      <select id="cfg-p1-native-model" class="select-input" data-cfg-p1-native-select style="min-width: 240px;">
                        ${buildModelOptions(this.draft.phase1.native_model, this.draftPhase1NativeCustom)}
                      </select>
                      ${
                        this.draftPhase1NativeCustom
                          ? `<input
                              type="text"
                              class="text-input"
                              data-cfg-p1-native-custom
                              value="${escapeHtml(this.draft.phase1.native_model)}"
                              placeholder="输入原生模型名称"
                              style="min-width: 220px;"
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
                    <span class="form-hint">例如 codex-mixin 本地网关 http://127.0.0.1:8241（回环地址自动绕过代理）</span>
                  </label>
                  <div class="form-control">
                    <div class="form-inline" style="flex-wrap: wrap; gap: 8px;">
                      <input
                        id="cfg-p1-gw-url"
                        type="text"
                        class="text-input mono"
                        data-cfg-p1-gw-url
                        value="${escapeHtml(this.draft.phase1.gateway_url)}"
                        placeholder="http://127.0.0.1:8241"
                        style="min-width: 250px;"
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
                    <span class="form-hint">仅填写环境变量名（如 DEEPSEEK_API_KEY），不存明文密钥；本地 codex-mixin 留空即可</span>
                  </label>
                  <div class="form-control">
                    <input
                      id="cfg-p1-gw-key-env"
                      type="text"
                      class="text-input mono"
                      data-cfg-p1-gw-key-env
                      value="${escapeHtml(this.draft.phase1.gateway_api_key_env)}"
                      placeholder="留空（本地网关免鉴权）"
                      style="min-width: 250px;"
                    />
                    ${renderOverrideBadge(ovP1GwKeyEnv)}
                  </div>
                </div>

                <div style="margin: 6px 0 10px;">
                  ${
                    gwProbe
                      ? gwProbe.ok
                        ? `<div class="banner banner-info" style="margin:0;">
                            <span>已连接 <span class="mono">${escapeHtml(gwProbe.endpoint)}</span>（${gwProbe.latency_ms}ms），从 <span class="mono">/v1/models</span> 拉取到 <strong>${gwModels.length}</strong> 个精确可用模型。请选择其一后点击底部「保存配置」。</span>
                          </div>`
                        : `<div class="banner banner-danger" style="margin:0;">
                            ${ICONS.warning}
                            <span>连接失败：${escapeHtml(gwProbe.error || '未知错误')}</span>
                          </div>`
                      : `<div class="muted" style="font-size: 12px;">点击上方「连接并获取模型」从网关实时拉取可用模型列表，由你直接选定精确模型 ID（不做自动名称映射）。</div>`
                  }
                </div>

                <div class="form-row">
                  <label class="form-label" for="cfg-p1-gw-model">
                    <span>网关模型（精确 ID）</span>
                    <span class="form-hint">直传所选精确 ID，不做前缀或别名映射</span>
                  </label>
                  <div class="form-control">
                    <div class="form-inline" style="flex-wrap: wrap; gap: 8px;">
                      ${
                        gwModels.length > 0
                          ? `<select id="cfg-p1-gw-model" class="select-input mono" data-cfg-p1-gw-model-select style="min-width: 300px; max-width: 100%;">
                              ${buildGatewayModelOptions()}
                            </select>`
                          : ''
                      }
                      ${
                        gwModels.length === 0 || this.draftGatewayModelCustom
                          ? `<input
                              id="${gwModels.length === 0 ? 'cfg-p1-gw-model' : 'cfg-p1-gw-model-custom'}"
                              type="text"
                              class="text-input mono"
                              data-cfg-p1-gw-model-input
                              value="${escapeHtml(this.draft.phase1.gateway_model)}"
                              placeholder="${
                                gwModels.length === 0
                                  ? '先点「连接并获取模型」获取并选择'
                                  : '输入网关精确模型 ID'
                              }"
                              style="min-width: 280px;"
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
                    <span class="form-hint">默认推荐 OpenAI Responses（原生支持 strict JSON Schema，避免结构化输出缺字段），也可按需手动切换</span>
                  </label>
                  <div class="form-control">
                    <select id="cfg-p1-gw-proto" class="select-input" data-cfg-p1-gw-proto style="min-width: 280px;">
                      <option value="openai_responses" ${
                        this.draft.phase1.gateway_protocol === 'openai_responses' ? 'selected' : ''
                      }>OpenAI Responses (/v1/responses, SSE + strict schema · 默认)</option>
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
                    <span class="form-hint">/v1/messages 传 thinking: disabled；/v1/responses 传 reasoning.effort: low（大幅提速省费）</span>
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
                    <span class="form-hint">Rust CLI 并行调用网关的最大并发数（1–8，对齐 Codex）</span>
                  </label>
                  <div class="form-control">
                    <div class="form-inline">
                      <input
                        id="cfg-p1-concurrency"
                        type="number"
                        min="1"
                        max="8"
                        step="1"
                        class="text-input"
                        data-cfg-p1-concurrency
                        value="${this.draft.phase1.concurrency}"
                        style="width: 90px;"
                      />
                      <span class="muted">并发</span>
                    </div>
                    ${renderOverrideBadge(ovP1Concurrency)}
                  </div>
                </div>

                <div class="form-row">
                  <label class="form-label">
                    <span>网关不可用时自动降级</span>
                    <span class="form-hint">手动 /consolidate-memory 时退回原生剥离代理；后台自动无头任务无法拉起子 Agent，不可用时会静默跳过</span>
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
        </div>

        <div class="config-card">
          <h3 class="config-section-title">
            <span>后台自动整理 (SessionStart)</span>
            <span class="badge ${isGateway ? 'badge-info' : 'badge-neutral'}">${isGateway ? '无头网关直连' : '原生子 Agent'}</span>
          </h3>

          <div class="form-row">
            <label class="form-label">
              <span>自动整理总开关</span>
              <span class="form-hint">${
                isGateway
                  ? '开启后任意仓库满足全局积压或时间阈值时，由 SessionStart 直接拉起无头 agy-memory consolidate auto（零子 Agent）'
                  : '开启后当前仓库满足积压或时间阈值时，注入 &lt;auto-consolidate-due&gt; 触发后台子 Agent 整理'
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
                    <span class="form-hint">网关模式下不启动子 Agent，也不写入 &lt;auto-consolidate-due&gt;；直接复用上方 Phase 1 与下方 Phase 2 网关模型</span>
                  </label>
                  <div class="form-control" style="display:flex; flex-direction:column; gap:8px;">
                    <div class="form-inline" style="flex-wrap:wrap; gap:8px;">
                      <span class="badge badge-neutral">Phase 1</span>
                      <span class="mono" style="font-size:12px;" data-cfg-auto-p1-model>${escapeHtml(curGwModel.trim() || '未选择')}</span>
                      <button type="button" class="btn btn-sm" data-cfg-jump="p1">调整</button>
                    </div>
                    <div class="form-inline" style="flex-wrap:wrap; gap:8px;">
                      <span class="badge badge-neutral">Phase 2</span>
                      <span class="mono" style="font-size:12px;" data-cfg-auto-p2-model>${escapeHtml(effectiveP2GwModel || '未选择')}</span>
                      <span class="muted" style="font-size:12px;" data-cfg-auto-p2-follow>${curP2GwModel.trim() ? '' : '（跟随 P1）'}</span>
                      <button type="button" class="btn btn-sm" data-cfg-jump="p2">调整</button>
                    </div>
                    ${
                      this.draft.phase1.fallback_to_native
                        ? '<span class="form-hint">注意：后台无头进程无法拉起子 Agent，网关不可用或模型不存在时本次触发将静默跳过。</span>'
                        : ''
                    }
                  </div>
                </div>
              `
              : `
                <div class="form-row">
                  <label class="form-label" for="cfg-auto-model">
                    <span>后台自动整理模型</span>
                    <span class="form-hint">写入 &lt;auto-consolidate-due&gt; 供后台 Memory Consolidator 子 Agent 使用</span>
                  </label>
                  <div class="form-control">
                    <div class="form-inline">
                      <select id="cfg-auto-model" class="select-input" data-cfg-auto-select style="min-width: 240px;">
                        ${buildModelOptions(this.draft.auto_consolidate.model, this.draftAutoCustom)}
                      </select>
                      ${
                        this.draftAutoCustom
                          ? `<input
                              type="text"
                              class="text-input"
                              data-cfg-auto-custom
                              value="${escapeHtml(this.draft.auto_consolidate.model)}"
                              placeholder="输入自定义模型名称"
                              style="min-width: 220px;"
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
                  class="text-input"
                  data-cfg-min-sessions
                  value="${this.draft.auto_consolidate.min_sessions}"
                  style="width: 110px;"
                />
                <span class="muted">条会话</span>
              </div>
              ${renderOverrideBadge(ovMinSessions)}
            </div>
          </div>

          <div class="form-row">
            <label class="form-label" for="cfg-max-hours">
              <span>最大整理间隔小时</span>
              <span class="form-hint">超过该时长且存在积压即触发；0 表示不按时间触发</span>
            </label>
            <div class="form-control">
              <div class="form-inline">
                <input
                  id="cfg-max-hours"
                  type="number"
                  min="0"
                  step="1"
                  class="text-input"
                  data-cfg-max-hours
                  value="${this.draft.auto_consolidate.max_hours}"
                  style="width: 110px;"
                />
                <span class="muted">小时</span>
              </div>
              ${renderOverrideBadge(ovMaxHours)}
            </div>
          </div>

          <div class="form-row">
            <label class="form-label" for="cfg-cooldown">
              <span>自动整理冷却分钟</span>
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
                  class="text-input"
                  data-cfg-cooldown
                  value="${this.draft.auto_consolidate.cooldown_minutes}"
                  style="width: 110px;"
                />
                <span class="muted">分钟</span>
              </div>
              ${renderOverrideBadge(ovCooldown)}
            </div>
          </div>

          <div class="form-row">
            <label class="form-label" for="cfg-min-idle">
              <span>最小空闲时间（分钟）</span>
              <span class="form-hint">会话静默达到该时长后才允许提取（0–10080 分钟，默认 10；0 表示不等待空闲）</span>
            </label>
            <div class="form-control">
              <div class="form-inline">
                <input
                  id="cfg-min-idle"
                  type="number"
                  min="0"
                  max="10080"
                  step="1"
                  class="text-input"
                  data-cfg-min-idle
                  value="${this.draft.auto_consolidate.min_idle_minutes ?? 10}"
                  style="width: 110px;"
                />
                <span class="muted">分钟</span>
              </div>
              ${renderOverrideBadge(ovMinIdle)}
            </div>
          </div>

          <div class="form-row">
            <label class="form-label" for="cfg-max-fail">
              <span>单会话最大失败次数</span>
              <span class="form-hint">Phase 1 连续提取失败达到此次数后停止自动重试（1–100 次，默认 3）</span>
            </label>
            <div class="form-control">
              <div class="form-inline">
                <input
                  id="cfg-max-fail"
                  type="number"
                  min="1"
                  max="100"
                  step="1"
                  class="text-input"
                  data-cfg-max-fail
                  value="${this.draft.auto_consolidate.max_fail_count ?? 3}"
                  style="width: 110px;"
                />
                <span class="muted">次</span>
              </div>
              ${renderOverrideBadge(ovMaxFail)}
            </div>
          </div>
        </div>

        <div class="config-card" id="cfg-card-p2">
          <h3 class="config-section-title">
            <span>Phase 2 手册合并</span>
            <span class="badge ${isGateway ? 'badge-info' : 'badge-neutral'}">${isGateway ? '网关直连（自动 & 手动）' : '原生模型'}</span>
          </h3>

          ${
            isGateway
              ? `
                <div class="form-row">
                  <label class="form-label" for="cfg-p2-gw-model">
                    <span>Phase 2 网关模型（可选）</span>
                    <span class="form-hint">留空则跟随 Phase 1 网关模型（共享上方拉取的 /v1/models 列表）</span>
                  </label>
                  <div class="form-control">
                    <div class="form-inline" style="flex-wrap:wrap;gap:8px;">
                      <select id="cfg-p2-gw-model" class="select-input mono" data-cfg-p2-gw-model-select style="min-width: 280px; max-width: 100%;">
                        ${buildPhase2GwModelOptions()}
                      </select>
                      ${
                        this.draftPhase2GwModelCustom
                          ? `<input
                              type="text"
                              class="text-input mono"
                              data-cfg-p2-gw-model-input
                              value="${escapeHtml(this.draft.phase2.gateway_model)}"
                              placeholder="输入 Phase 2 精确模型 ID"
                              style="min-width: 240px;"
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
                    <span class="form-hint">留空则跟随 Phase 1 协议（当前：${escapeHtml(this.draft.phase1.gateway_protocol)}）；混用跨协议模型时可单独指定</span>
                  </label>
                  <div class="form-control">
                    <select id="cfg-p2-gw-proto" class="select-input" data-cfg-p2-gw-proto style="min-width: 280px;">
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
                    <span class="form-hint">默认关闭以保持 medium 推理质量</span>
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
                    <span class="form-hint">传递给 /v1/responses reasoning.effort</span>
                  </label>
                  <div class="form-control">
                    <select id="cfg-p2-effort" class="select-input" data-cfg-p2-effort style="min-width: 160px;">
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
                    <span class="form-hint">仅当使用 /consolidate-memory 且网关降级至原生模式时生效</span>
                  </label>
                  <div class="form-control">
                    <div class="form-inline">
                      <select id="cfg-manual-model" class="select-input" data-cfg-manual-select style="min-width: 240px;">
                        ${buildModelOptions(this.draft.manual_consolidate.model, this.draftManualCustom)}
                      </select>
                      ${
                        this.draftManualCustom
                          ? `<input
                              type="text"
                              class="text-input"
                              data-cfg-manual-custom
                              value="${escapeHtml(this.draft.manual_consolidate.model)}"
                              placeholder="输入自定义模型名称"
                              style="min-width: 220px;"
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
                      <select id="cfg-manual-model" class="select-input" data-cfg-manual-select style="min-width: 240px;">
                        ${buildModelOptions(this.draft.manual_consolidate.model, this.draftManualCustom)}
                      </select>
                      ${
                        this.draftManualCustom
                          ? `<input
                              type="text"
                              class="text-input"
                              data-cfg-manual-custom
                              value="${escapeHtml(this.draft.manual_consolidate.model)}"
                              placeholder="输入自定义模型名称"
                              style="min-width: 220px;"
                            />`
                          : ''
                      }
                    </div>
                    ${renderOverrideBadge(ovManualModel)}
                  </div>
                </div>
                <div class="muted" style="font-size: 12px;">
                  切换上方 Phase 1 为「连接网关直调 API」后，可在此配置独立的 Phase 2 网关模型、思考开关与推理强度。
                </div>
              `
          }
        </div>

        <div class="config-card">
          <h3 class="config-section-title">自动更新与版本（关于与更新）</h3>

          <div class="form-row">
            <label class="form-label">
              <span>后台自动检查并更新</span>
              <span class="form-hint">SessionStart 按冷却周期静默拉取 GitHub Releases 并自动校验/回滚</span>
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
              <span class="form-hint">Stable 仅稳定版；Beta 含预发布版本</span>
            </label>
            <div class="form-control">
              <select id="cfg-update-channel" class="select-input" data-cfg-update-channel style="min-width: 180px;">
                <option value="stable" ${this.draft.update.channel === 'stable' ? 'selected' : ''}>Stable (稳定版)</option>
                <option value="beta" ${this.draft.update.channel === 'beta' ? 'selected' : ''}>Beta (含预发布)</option>
              </select>
              ${renderOverrideBadge(ovUpdateChannel)}
            </div>
          </div>

          <div class="form-row">
            <label class="form-label" for="cfg-update-interval">
              <span>后台检查间隔小时</span>
              <span class="form-hint">控制自动检查冷却时间（&ge; 1 小时）</span>
            </label>
            <div class="form-control">
              <div class="form-inline">
                <input
                  id="cfg-update-interval"
                  type="number"
                  min="1"
                  step="1"
                  class="text-input"
                  data-cfg-update-interval
                  value="${this.draft.update.check_interval_hours}"
                  style="width: 110px;"
                />
                <span class="muted">小时</span>
              </div>
            </div>
          </div>

          ${this.renderUpdateStatus(vm)}
        </div>

        <div class="config-footer">
          <span class="muted" style="font-size: 12px;">
            ${dirty ? '存在未保存的更改' : '当前表单与已保存配置一致'}
          </span>
          <div class="row-actions">
            <button type="button" class="btn" data-cfg-reset ${vm.saving ? 'disabled' : ''}>恢复默认</button>
            <button type="button" class="btn btn-primary" data-cfg-save ${vm.saving ? 'disabled' : ''}>
              ${vm.saving ? '正在保存…' : '保存配置'}
            </button>
          </div>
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
      ? `<div class="banner banner-warning" style="margin-top:0; margin-bottom:10px;">
          ${ICONS.warning}
          <span>检测到磁盘上的 <span class="mono">agy-memory</span> 二进制已更新（当前进程：${escapeHtml(
            rt?.stale_reason === 'deleted' ? '旧二进制已替换' : 'inode 已变更',
          )}）。点击「重启后端服务」可原地热切换（保留 stdio 连接）；若界面或工具清单有变化，请同步重开面板或刷新插件。</span>
        </div>`
      : '';
    const runtimeLine = rt
      ? `<div class="muted" style="font-size:12px; margin-bottom:8px;" title="${escapeHtml(rt.binary_path || '')}">
          当前运行后端：<span class="mono">v${escapeHtml(rt.running_version)}</span>
          ${
            stale
              ? ' · <span class="badge badge-warning" style="padding:0 6px;font-size:10px;">待重启切换</span>'
              : ' · <span class="badge badge-success" style="padding:0 6px;font-size:10px;">已同步</span>'
          }
        </div>`
      : '';
    const summaryRows = chk
      ? `
        <div class="meta-grid" style="margin-top: 12px;">
          <div class="meta-item">
            <span class="meta-key">agy-memory 版本</span>
            <span class="meta-val mono">
              v${escapeHtml(agy?.current_version || '?')}
              ${
                agy?.update_available
                  ? ` → <strong>${escapeHtml(agy.latest_tag || agy.latest_version || '')}</strong>`
                  : agy?.error
                    ? ` (检查失败)`
                    : ` (已是最新)`
              }
            </span>
          </div>
          <div class="meta-item">
            <span class="meta-key">engram 依赖版本</span>
            <span class="meta-val mono">
              ${eng?.current_version ? `v${escapeHtml(eng.current_version)}` : '未检测到'}
              ${
                eng?.update_available
                  ? ` → <strong>${escapeHtml(eng.latest_tag || eng.latest_version || '')}</strong>`
                  : eng?.error
                    ? ` (检查失败)`
                    : eng
                      ? ` (已是最新)`
                      : ''
              }
            </span>
          </div>
          <div class="meta-item" style="grid-column: 1 / -1;">
            <span class="meta-key">上次检查时间</span>
            <span class="meta-val">${escapeHtml(formatLocalTime(chk.checked_at, true))}</span>
          </div>
          ${
            agy?.error
              ? `<div class="meta-item" style="grid-column: 1 / -1;"><span class="meta-key">agy-memory 错误</span><span class="meta-val" style="color:var(--danger,#dc2626);">${escapeHtml(
                  agy.error,
                )}</span></div>`
              : ''
          }
          ${
            eng?.error
              ? `<div class="meta-item" style="grid-column: 1 / -1;"><span class="meta-key">engram 错误</span><span class="meta-val" style="color:var(--danger,#dc2626);">${escapeHtml(
                  eng.error,
                )}</span></div>`
              : ''
          }
          ${
            agy?.release_notes
              ? `<div class="meta-item" style="grid-column: 1 / -1;"><span class="meta-key">更新说明</span><span class="meta-val" style="white-space:pre-wrap;">${escapeHtml(
                  agy.release_notes,
                )}</span></div>`
              : ''
          }
        </div>
      `
      : `<div class="muted" style="font-size:12px; margin-top:10px;">点击「检查更新」查询 sunstrikes/agy-memory 与 engram 最新 GitHub Release。</div>`;

    return `
      <div style="border-top: 1px solid var(--border, rgba(128,128,128,0.2)); padding-top: 12px; margin-top: 6px;">
        ${staleBanner}
        ${runtimeLine}
        <div class="row-actions" style="flex-wrap: wrap; gap: 8px;">
          <button type="button" class="btn" data-upd-check ${busy ? 'disabled' : ''}>
            ${vm.checkingUpdate ? '正在检查…' : '检查更新'}
          </button>
          <button type="button" class="btn ${stale ? '' : 'btn-primary'}" data-upd-apply-agy ${busy ? 'disabled' : ''}>
            ${vm.updatingTarget === 'agy_memory' ? '正在更新…' : '一键更新 agy-memory'}
          </button>
          <button type="button" class="btn" data-upd-apply-engram ${busy ? 'disabled' : ''}>
            ${vm.updatingTarget === 'engram' ? '正在更新…' : '更新 engram 依赖'}
          </button>
          <button type="button" class="btn ${stale ? 'btn-primary' : ''}" data-upd-restart ${busy ? 'disabled' : ''} title="原地 exec() 热重启 mcp-ui 后端进程，保留 stdio 连接">
            ${vm.restarting ? '正在重启…' : '重启后端服务'}
          </button>
        </div>
        ${summaryRows}
      </div>
    `;
  }

  private bindEvents(presets: string[]): void {
    if (!this.container) return;

    this.container.querySelectorAll<HTMLButtonElement>('[data-cfg-jump]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const target = btn.dataset.cfgJump === 'p1' ? '#cfg-card-p1' : '#cfg-card-p2';
        this.container?.querySelector(target)?.scrollIntoView({ behavior: 'smooth', block: 'start' });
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
        this.validationError = '最大整理间隔小时必须为不小于 0 的整数。';
        this.render();
        return;
      }
      if (
        !Number.isInteger(this.draft.auto_consolidate.cooldown_minutes) ||
        this.draft.auto_consolidate.cooldown_minutes < 1 ||
        this.draft.auto_consolidate.cooldown_minutes > 10080
      ) {
        this.validationError = '自动整理冷却分钟必须为 1 到 10080 之间的整数。';
        this.render();
        return;
      }
      const minIdleMinutes = this.draft.auto_consolidate.min_idle_minutes ?? 10;
      if (!Number.isInteger(minIdleMinutes) || minIdleMinutes < 0 || minIdleMinutes > 10080) {
        this.validationError = '最小空闲时间必须为 0 到 10080 之间的整数。';
        this.render();
        return;
      }
      const maxFailCount = this.draft.auto_consolidate.max_fail_count ?? 3;
      if (!Number.isInteger(maxFailCount) || maxFailCount < 1 || maxFailCount > 100) {
        this.validationError = '单会话最大失败次数必须为 1 到 100 之间的整数。';
        this.render();
        return;
      }
      if (!Number.isInteger(this.draft.update.check_interval_hours) || this.draft.update.check_interval_hours < 1) {
        this.validationError = '后台检查间隔小时必须为不小于 1 的整数。';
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
      });
    });
  }

  private syncDirtyText(): void {
    const serverCfg = this.lastVm?.data?.config;
    const footerSpan = this.container?.querySelector<HTMLSpanElement>('.config-footer > span');
    if (serverCfg && footerSpan) {
      const dirty = !configsEqual(this.draft, serverCfg);
      footerSpan.textContent = dirty ? '存在未保存的更改' : '当前表单与已保存配置一致';
    }
    const p1El = this.container?.querySelector<HTMLSpanElement>('[data-cfg-auto-p1-model]');
    const p2El = this.container?.querySelector<HTMLSpanElement>('[data-cfg-auto-p2-model]');
    const p2FollowEl = this.container?.querySelector<HTMLSpanElement>('[data-cfg-auto-p2-follow]');
    const p1Id = this.draft.phase1.gateway_model.trim();
    const p2Id = this.draft.phase2.gateway_model.trim();
    if (p1El) p1El.textContent = p1Id || '未选择';
    if (p2El) p2El.textContent = p2Id || p1Id || '未选择';
    if (p2FollowEl) p2FollowEl.textContent = p2Id ? '' : '（跟随 P1）';
  }
}
