import './styles.css';
import { MemoryApiBridge } from './api';
import { DrawerView } from './components/drawer';
import { ModalManager } from './components/modal';
import { ToastManager } from './components/toast';
import { ConfigTabView } from './tabs/config';
import { HandbooksTabView } from './tabs/handbooks';
import { OverviewTabView, type OverviewFilterState } from './tabs/overview';
import type {
  ActiveTab,
  ConfigData,
  ConfigResponse,
  GatewayProbeResult,
  HandbooksResponse,
  ListMemoriesResponse,
  MemoryDetail,
  MemoryListItem,
  OpsStatus,
  OverviewData,
  RolloutDetail,
  RolloutSummaryItem,
  UpdateChannel,
  UpdateCheckResult,
} from './types';
import { escapeHtml, formatNumber, ICONS } from './utils';

class AgyMemoryApp {
  private readonly bridge = new MemoryApiBridge();
  private readonly toast = new ToastManager();
  private readonly modal = new ModalManager();
  private readonly drawer: DrawerView;
  private readonly overviewTab: OverviewTabView;
  private readonly handbooksTab: HandbooksTabView;
  private readonly configTab: ConfigTabView;

  private activeTab: ActiveTab = 'overview';
  private statusMode: 'loading' | 'ready' | 'error' = 'loading';
  private refreshing = false;

  // Tab 1 state
  private overview: OverviewData | null = null;
  private ops: OpsStatus | null = null;
  private triggeringConsolidate = false;
  private awaitingLeaseStart = false;
  private awaitingLeaseStartedAt = 0;
  private trackedLeaseRunId: string | null = null;
  private lastRunIdBeforeTrigger: string | null = null;
  private opsPollTimer: number | null = null;
  private releasingLease = false;
  private listResponse: ListMemoriesResponse | null = null;
  private listLoading = false;
  private listError: string | null = null;
  private listRequestSeq = 0;
  private overviewRequestSeq = 0;
  private userFiltered = false;
  private searchTimer: number | null = null;
  private selectedIds = new Set<number>();
  private filter: OverviewFilterState = {
    query: '',
    project: '',
    mem_type: '',
    important_only: false,
    deleted_only: false,
    sort_by: 'usage',
    limit: 25,
    offset: 0,
  };

  // Tab 2 state
  private handbooks: HandbooksResponse | null = null;
  private handbooksLoading = false;
  private handbooksError: string | null = null;
  private selectedScope: string | undefined = undefined;

  // Tab 3 state
  private configRes: ConfigResponse | null = null;
  private configLoading = false;
  private configSaving = false;
  private configError: string | null = null;
  private gatewayProbe: GatewayProbeResult | null = null;
  private fetchingGatewayModels = false;
  private updateCheck: UpdateCheckResult | null = null;
  private checkingUpdate = false;
  private updatingTarget: 'agy_memory' | 'engram' | null = null;
  private restartingServer = false;

  // DOM slots
  private rootEl: HTMLElement | null = null;
  private tabContentEl: HTMLElement | null = null;
  private statusDotEl: HTMLElement | null = null;
  private statusLabelEl: HTMLElement | null = null;
  private refreshBtnEl: HTMLButtonElement | null = null;
  private tabButtons = new Map<ActiveTab, HTMLButtonElement>();
  private overviewMounted = false;

  constructor() {
    this.drawer = new DrawerView({
      onTogglePin: (detail) => {
        void this.handlePinToggle(detail.id, !detail.pinned);
      },
      onUpdateMemory: async (detail, patch) => {
        const res = await this.bridge.mutateMemory({
          action: 'update',
          ids: [detail.id],
          title: patch.title,
          mem_type: patch.mem_type,
          content: patch.content,
        });
        if (!res.ok) throw new Error(res.message || '更新失败');
        this.toast.show(res.message || `已更新记忆 #${detail.id}`, 'success');
        await Promise.all([this.loadOverview(), this.loadMemories(), this.refreshDrawerIfMemory(detail.id)]);
      },
      onSoftDeleteMemory: (detail) => {
        this.requestSoftDelete([
          {
            id: detail.id,
            title: detail.title,
            preview: '',
            mem_type: detail.mem_type,
            project: detail.project,
            scope: detail.scope,
            topic_key: detail.topic_key,
            pinned: detail.pinned,
            created_at: detail.created_at,
            updated_at: detail.updated_at,
            deleted_at: detail.deleted_at,
            revision_count: detail.revision_count,
            usage_count: detail.usage_count,
            last_usage: detail.last_usage,
            is_important: detail.is_important,
          },
        ]);
      },
      onRestoreMemory: (detail) => {
        void this.executeRestore([detail.id]);
      },
      onHardDeleteMemory: (detail) => {
        this.confirmHardDelete([
          {
            id: detail.id,
            title: detail.title,
            preview: '',
            mem_type: detail.mem_type,
            project: detail.project,
            scope: detail.scope,
            topic_key: detail.topic_key,
            pinned: detail.pinned,
            created_at: detail.created_at,
            updated_at: detail.updated_at,
            deleted_at: detail.deleted_at,
            revision_count: detail.revision_count,
            usage_count: detail.usage_count,
            last_usage: detail.last_usage,
            is_important: detail.is_important,
          },
        ]);
      },
      onForgetMemory: (detail) => {
        this.confirmForgetMemory(detail);
      },
      onOpenPairedRollout: (relPath) => {
        void this.openRolloutDrawer(relPath);
      },
      onDeleteRollout: (detail) => {
        this.confirmDeleteRollout({
          rel_path: detail.rel_path,
          filename: detail.filename,
          created_at: detail.created_at,
          size_bytes: detail.size_bytes,
          usage_count: detail.usage_count,
          last_usage: detail.last_usage,
          paired_engram_topic: detail.paired_engram_topic,
        });
      },
    });

    this.overviewTab = new OverviewTabView({
      onFilterChange: (patch, resetOffset = true) => {
        this.userFiltered = true;
        const trashChanged =
          patch.deleted_only !== undefined && patch.deleted_only !== this.filter.deleted_only;
        this.filter = {
          ...this.filter,
          ...patch,
          offset: resetOffset ? 0 : patch.offset ?? this.filter.offset,
        };
        if (trashChanged) {
          this.selectedIds.clear();
        }
        this.renderActiveTab();
        void this.loadMemories();
      },
      onQueryInput: (query) => {
        this.userFiltered = true;
        this.filter.query = query;
        this.filter.offset = 0;
        if (this.searchTimer !== null) {
          window.clearTimeout(this.searchTimer);
        }
        this.searchTimer = window.setTimeout(() => {
          this.searchTimer = null;
          void this.loadMemories();
        }, 280);
      },
      onPageChange: (nextOffset) => {
        this.userFiltered = true;
        this.filter.offset = nextOffset;
        void this.loadMemories();
      },
      onToggleSelect: (id, checked) => {
        if (checked) this.selectedIds.add(id);
        else this.selectedIds.delete(id);
        this.renderActiveTab();
      },
      onToggleSelectAll: (ids, checked) => {
        for (const id of ids) {
          if (checked) this.selectedIds.add(id);
          else this.selectedIds.delete(id);
        }
        this.renderActiveTab();
      },
      onClearSelection: () => {
        this.selectedIds.clear();
        this.renderActiveTab();
      },
      onOpenMemoryDetail: (id) => {
        void this.openMemoryDrawer(id);
      },
      onTogglePin: (item) => {
        void this.handlePinToggle(item.id, !item.pinned);
      },
      onSoftDelete: (items) => {
        this.requestSoftDelete(items);
      },
      onRestore: (ids) => {
        void this.executeRestore(ids);
      },
      onHardDelete: (items) => {
        this.confirmHardDelete(items);
      },
      onBatchPin: (ids, pin) => {
        void this.executeBatchPin(ids, pin);
      },
      onOpenCreateMemory: () => {
        this.openCreateMemoryModal();
      },
      onTriggerConsolidate: () => {
        void this.triggerConsolidate();
      },
      onReleaseLease: (runId) => {
        void this.releaseLease(runId);
      },
    });

    this.handbooksTab = new HandbooksTabView({
      onSelectScope: (scope) => {
        this.selectedScope = scope;
        void this.loadHandbooks(scope);
      },
      onPreviewRollout: (relPath) => {
        void this.openRolloutDrawer(relPath);
      },
      onDeleteRollout: (item) => {
        this.confirmDeleteRollout(item);
      },
      onSaveHandbook: async (scope, file, content) => {
        const res = await this.bridge.mutateHandbook({ action: 'save_handbook', scope, file, content });
        if (!res.ok) throw new Error(res.message || '保存失败');
        this.toast.show(res.message, 'success', 4000);
        await Promise.all([this.loadHandbooks(scope), this.loadOverview()]);
      },
      onAddNote: async (slug, content) => {
        const res = await this.bridge.mutateHandbook({ action: 'add_note', slug, content });
        if (!res.ok) throw new Error(res.message || '添加笔记失败');
        this.toast.show(res.message, 'success', 3200);
        await Promise.all([this.loadHandbooks(this.selectedScope), this.loadOps()]);
      },
      onDeleteNote: async (filename) => {
        const res = await this.bridge.mutateHandbook({ action: 'delete_note', filename });
        if (!res.ok) throw new Error(res.message || '删除笔记失败');
        this.toast.show(res.message, 'success', 3200);
        await Promise.all([this.loadHandbooks(this.selectedScope), this.loadOps()]);
      },
      onResetScope: (scope) => {
        this.confirmResetScope(scope);
      },
    });

    this.configTab = new ConfigTabView({
      onSave: async (cfg) => {
        await this.saveConfig(cfg);
      },
      onFetchGatewayModels: async (gatewayUrl, gatewayApiKeyEnv) => {
        await this.fetchGatewayModels(gatewayUrl, gatewayApiKeyEnv);
      },
      onCheckUpdate: async (channel) => {
        await this.checkForUpdates(channel);
      },
      onApplyUpdate: async (target, channel) => {
        await this.applyUpdate(target, channel);
      },
      onRestartServer: async () => {
        await this.restartServer();
      },
      onResetDefaults: () => {
        this.toast.show('已填入默认配置，请点击「保存配置」写入磁盘', 'info', 2800);
      },
    });
  }

  start(root: HTMLElement): void {
    this.rootEl = root;
    window.addEventListener('beforeunload', () => this.stopOpsPolling());
    // Kick off ui/initialize postMessage BEFORE building initial skeleton DOM
    // so the host handshake overlaps with the first paint.
    void this.bridge.connect({
      onToolInput: () => {
        if (!this.overview && !this.listResponse) {
          this.setStatus('loading', '正在载入面板…');
        }
      },
      onInitialOverview: (overview, initialMemories, fromLateToolResult) => {
        if (fromLateToolResult && (this.overview || this.userFiltered)) {
          return;
        }
        ++this.overviewRequestSeq;
        this.overview = overview;
        this.setStatus('ready', `${formatNumber(overview.active_memories)} 条有效记忆`);
        if (initialMemories && (!fromLateToolResult || !this.listResponse)) {
          ++this.listRequestSeq;
          this.listResponse = initialMemories;
          this.listLoading = false;
          this.listError = null;
          this.renderActiveTab();
        } else if (!this.listResponse && !this.listLoading) {
          this.renderActiveTab();
          // Compatibility fallback for older backends without initial_memories
          void this.loadMemories();
        } else {
          this.renderActiveTab();
        }
        void this.loadOps();
      },
      onFallbackLoad: () => {
        void this.loadInitialFallback();
      },
      onConnectError: (err) => {
        this.setStatus('error', '连接异常');
        this.listError = err.message;
        this.renderActiveTab();
        this.toast.show(`MCP 连接失败：${err.message}`, 'error', 6000);
      },
    });
    this.renderShell();
    this.renderActiveTab();
  }

  private renderShell(): void {
    if (!this.rootEl) return;
    this.rootEl.innerHTML = `
      <div class="app-shell">
        <header class="topbar">
          <div class="topbar-left">
            <div class="brand">
              <span class="brand-icon">${ICONS.brain}</span>
              <span>记忆</span>
            </div>
            <nav class="tabs" role="tablist" aria-label="记忆面板导航">
              <button type="button" class="tab-btn active" role="tab" data-tab="overview">
                <span>记忆总览</span>
              </button>
              <button type="button" class="tab-btn" role="tab" data-tab="handbooks">
                ${ICONS.book}<span>双层手册</span>
              </button>
              <button type="button" class="tab-btn" role="tab" data-tab="config">
                ${ICONS.sliders}<span>配置</span>
              </button>
            </nav>
          </div>
          <div class="topbar-right">
            <span class="status-pill">
              <span class="status-dot loading" data-status-dot></span>
              <span data-status-label>正在连接…</span>
            </span>
            <button type="button" class="btn btn-sm" data-refresh-btn title="刷新当前页签">
              <span data-refresh-icon style="display:inline-flex;">${ICONS.refresh}</span>
              <span>刷新</span>
            </button>
          </div>
        </header>

        <main class="main-content" data-tab-content></main>
        <div data-drawer-host></div>
        <div data-modal-host></div>
        <div class="toast-container" data-toast-host></div>
      </div>
    `;

    this.tabContentEl = this.rootEl.querySelector('[data-tab-content]');
    this.statusDotEl = this.rootEl.querySelector('[data-status-dot]');
    this.statusLabelEl = this.rootEl.querySelector('[data-status-label]');
    this.refreshBtnEl = this.rootEl.querySelector('[data-refresh-btn]');

    const drawerHost = this.rootEl.querySelector<HTMLElement>('[data-drawer-host]');
    const modalHost = this.rootEl.querySelector<HTMLElement>('[data-modal-host]');
    const toastHost = this.rootEl.querySelector<HTMLElement>('[data-toast-host]');

    if (drawerHost) this.drawer.mount(drawerHost);
    if (modalHost) this.modal.mount(modalHost);
    if (toastHost) this.toast.mount(toastHost);

    this.rootEl.querySelectorAll<HTMLButtonElement>('[data-tab]').forEach((btn) => {
      const tab = btn.dataset.tab as ActiveTab;
      this.tabButtons.set(tab, btn);
      btn.addEventListener('click', () => this.switchTab(tab));
    });

    this.refreshBtnEl?.addEventListener('click', () => {
      void this.refreshCurrentTab();
    });
  }

  private setStatus(mode: 'loading' | 'ready' | 'error', text: string): void {
    this.statusMode = mode;
    if (this.statusDotEl) {
      this.statusDotEl.className = `status-dot${mode === 'ready' ? '' : ' ' + mode}`;
    }
    if (this.statusLabelEl) {
      this.statusLabelEl.textContent = text;
    }
  }

  private setRefreshing(flag: boolean): void {
    this.refreshing = flag;
    if (this.refreshBtnEl) {
      this.refreshBtnEl.disabled = flag;
      const iconWrap = this.refreshBtnEl.querySelector('[data-refresh-icon]');
      if (iconWrap) {
        iconWrap.classList.toggle('spin', flag);
      }
    }
  }

  private switchTab(tab: ActiveTab): void {
    if (this.activeTab === tab) return;
    this.activeTab = tab;
    this.overviewMounted = false;
    this.tabButtons.forEach((btn, key) => {
      btn.classList.toggle('active', key === tab);
      btn.setAttribute('aria-selected', String(key === tab));
    });
    this.renderActiveTab();

    if (tab === 'overview') {
      if (!this.overview) void this.loadOverview();
      if (!this.listResponse && !this.listLoading) void this.loadMemories();
    } else if (tab === 'handbooks') {
      if (!this.handbooks && !this.handbooksLoading) {
        void this.loadHandbooks(this.selectedScope);
      }
    } else if (tab === 'config') {
      if (!this.configRes && !this.configLoading) {
        void this.loadConfig(true);
      }
    }
  }

  private renderActiveTab(): void {
    if (!this.tabContentEl) return;

    if (this.activeTab === 'overview') {
      const vm = {
        overview: this.overview,
        ops: this.ops,
        triggeringConsolidate: this.triggeringConsolidate,
        awaitingLeaseStart: this.awaitingLeaseStart,
        releasingLease: this.releasingLease,
        list: this.listResponse,
        listLoading: this.listLoading,
        listError: this.listError,
        filter: this.filter,
        selectedIds: this.selectedIds,
      };
      if (!this.overviewMounted) {
        this.overviewTab.mount(this.tabContentEl, vm);
        this.overviewMounted = true;
      } else {
        this.overviewTab.update(vm);
      }
      return;
    }

    if (this.activeTab === 'handbooks') {
      this.handbooksTab.mount(this.tabContentEl, {
        data: this.handbooks,
        loading: this.handbooksLoading,
        error: this.handbooksError,
      });
      return;
    }

    this.configTab.mount(this.tabContentEl, {
      data: this.configRes,
      loading: this.configLoading,
      saving: this.configSaving,
      error: this.configError,
      gatewayProbe: this.gatewayProbe,
      fetchingGatewayModels: this.fetchingGatewayModels,
      updateCheck: this.updateCheck,
      checkingUpdate: this.checkingUpdate,
      updatingTarget: this.updatingTarget,
      restarting: this.restartingServer,
    });
  }

  private async loadInitialFallback(): Promise<void> {
    if (this.overview && this.listResponse) return;
    if (!this.overview) {
      this.setStatus('loading', '正在拉取数据…');
    }
    const tasks: Promise<void>[] = [];
    if (!this.overview) tasks.push(this.loadOverview());
    if (!this.ops) tasks.push(this.loadOps());
    if (!this.listResponse && !this.listLoading) tasks.push(this.loadMemories());
    if (tasks.length > 0) await Promise.all(tasks);
  }

  private async refreshCurrentTab(): Promise<void> {
    if (this.refreshing) return;
    this.setRefreshing(true);
    try {
      if (this.activeTab === 'overview') {
        await Promise.all([this.loadOverview(), this.loadOps(), this.loadMemories()]);
      } else if (this.activeTab === 'handbooks') {
        await this.loadHandbooks(this.selectedScope);
      } else {
        await this.loadConfig(true);
      }
      this.toast.show('已刷新数据', 'info', 1800);
    } finally {
      this.setRefreshing(false);
    }
  }

  private stopOpsPolling(): void {
    if (this.opsPollTimer !== null) {
      window.clearTimeout(this.opsPollTimer);
      this.opsPollTimer = null;
    }
  }

  private scheduleOpsPoll(delayMs: number): void {
    this.stopOpsPolling();
    this.opsPollTimer = window.setTimeout(() => {
      this.opsPollTimer = null;
      void this.loadOps();
    }, delayMs);
  }

  private async refreshAfterConsolidationDone(ops: OpsStatus): Promise<void> {
    const tasks: Promise<void>[] = [this.loadOverview(), this.loadMemories()];
    if (this.activeTab === 'handbooks' || this.handbooks) {
      tasks.push(this.loadHandbooks(this.selectedScope));
    }
    await Promise.all(tasks);
    const lr = ops.last_run;
    if (lr?.status === 'failed') {
      const snippet = (lr.error_message || '未知错误').split('\n')[0].slice(0, 120);
      this.toast.show(`后台整理失败：${snippet}`, 'error', 6500);
    } else if (lr?.status === 'finished') {
      this.toast.show(`后台整理完成：处理 ${formatNumber(lr.sessions_processed)} 条会话`, 'success', 4500);
    }
  }

  private async loadOps(): Promise<void> {
    try {
      const ops = await this.bridge.getOpsStatus();
      this.ops = ops;

      if (ops.active_lease) {
        this.awaitingLeaseStart = false;
        this.trackedLeaseRunId = ops.active_lease.run_id;
        this.scheduleOpsPoll(3000);
      } else if (this.trackedLeaseRunId !== null) {
        this.trackedLeaseRunId = null;
        this.awaitingLeaseStart = false;
        this.stopOpsPolling();
        if (this.activeTab === 'overview') this.renderActiveTab();
        await this.refreshAfterConsolidationDone(ops);
        return;
      } else if (this.awaitingLeaseStart) {
        const latestId = ops.last_run?.run_id ?? null;
        if (latestId && latestId !== this.lastRunIdBeforeTrigger) {
          this.awaitingLeaseStart = false;
          this.stopOpsPolling();
          if (this.activeTab === 'overview') this.renderActiveTab();
          await this.refreshAfterConsolidationDone(ops);
          return;
        }
        if (Date.now() - this.awaitingLeaseStartedAt < 15_000) {
          this.scheduleOpsPoll(1500);
        } else {
          this.awaitingLeaseStart = false;
          this.stopOpsPolling();
          await this.loadOverview();
          this.toast.show('后台整理未创建新租约（可能无待处理变更或网关不可达）', 'info', 4500);
        }
      } else {
        this.stopOpsPolling();
      }

      if (this.activeTab === 'overview') this.renderActiveTab();
    } catch {
      if (this.awaitingLeaseStart || this.trackedLeaseRunId !== null) {
        this.scheduleOpsPoll(3000);
      }
    }
  }

  private async triggerConsolidate(): Promise<void> {
    this.triggeringConsolidate = true;
    if (this.activeTab === 'overview') this.renderActiveTab();
    try {
      const res = await this.bridge.triggerConsolidate();
      this.toast.show(res.message, res.started ? 'success' : 'warning', 4500);
      if (res.started) {
        this.awaitingLeaseStart = true;
        this.awaitingLeaseStartedAt = Date.now();
        this.lastRunIdBeforeTrigger = this.ops?.last_run?.run_id ?? null;
        this.trackedLeaseRunId = null;
        this.scheduleOpsPoll(1200);
      } else {
        await this.loadOps();
      }
    } catch (err) {
      this.toast.show(err instanceof Error ? err.message : String(err), 'error', 5000);
    } finally {
      this.triggeringConsolidate = false;
      if (this.activeTab === 'overview') this.renderActiveTab();
    }
  }

  private async releaseLease(runId: string): Promise<void> {
    this.releasingLease = true;
    if (this.activeTab === 'overview') this.renderActiveTab();
    try {
      await this.bridge.releaseLease(runId);
      this.awaitingLeaseStart = false;
      this.trackedLeaseRunId = null;
      this.stopOpsPolling();
      this.toast.show(`已释放租约 ${runId}`, 'success', 3200);
      await Promise.all([this.loadOps(), this.loadOverview()]);
    } catch (err) {
      this.toast.show(`释放租约失败：${err instanceof Error ? err.message : String(err)}`, 'error', 5000);
    } finally {
      this.releasingLease = false;
      if (this.activeTab === 'overview') this.renderActiveTab();
    }
  }

  private openCreateMemoryModal(): void {
    const defProj = this.filter.project || 'global';
    this.modal.open({
      title: '新建记忆',
      bodyHtml: `
        <div class="field-stack">
          <label class="field-label" for="cm-title">标题 *</label>
          <input id="cm-title" type="text" class="text-input" data-cm-title placeholder="简明总结" />
        </div>
        <div class="form-grid-2">
          <div class="field-stack">
            <label class="field-label" for="cm-type">类型</label>
            <select id="cm-type" class="select-input" data-cm-type>
              <option value="manual">manual</option>
              <option value="decision">decision</option>
              <option value="architecture">architecture</option>
              <option value="preference">preference</option>
              <option value="bugfix">bugfix</option>
              <option value="pattern">pattern</option>
              <option value="discovery">discovery</option>
            </select>
          </div>
          <div class="field-stack">
            <label class="field-label" for="cm-scope">作用域</label>
            <select id="cm-scope" class="select-input" data-cm-scope>
              <option value="project">project</option>
              <option value="personal">personal</option>
              <option value="global">global</option>
            </select>
          </div>
        </div>
        <div class="form-grid-2">
          <div class="field-stack">
            <label class="field-label" for="cm-proj">项目</label>
            <input id="cm-proj" type="text" class="text-input mono" data-cm-proj value="${escapeHtml(defProj)}" />
          </div>
          <div class="field-stack">
            <label class="field-label" for="cm-topic">topic_key（可选）</label>
            <input id="cm-topic" type="text" class="text-input mono" data-cm-topic placeholder="如 adr/cache" />
          </div>
        </div>
        <div class="field-stack">
          <label class="field-label" for="cm-content">正文 *</label>
          <textarea id="cm-content" class="textarea" data-cm-content placeholder="填写记忆正文（保存时自动脱敏）"></textarea>
        </div>
        <div data-cm-err></div>
      `,
      actions: [
        { id: 'cancel', label: '取消' },
        { id: 'save', label: '创建记忆', variant: 'primary' },
      ],
      onAction: async (id, dlg) => {
        if (id !== 'save') return;
        const title = dlg.querySelector<HTMLInputElement>('[data-cm-title]')?.value.trim() ?? '';
        const content = dlg.querySelector<HTMLTextAreaElement>('[data-cm-content]')?.value ?? '';
        const errEl = dlg.querySelector<HTMLElement>('[data-cm-err]');
        if (!title || !content.trim()) {
          if (errEl) errEl.innerHTML = `<div class="banner banner-danger" style="margin:0;">标题和正文不能为空</div>`;
          return true;
        }
        try {
          const res = await this.bridge.mutateMemory({
            action: 'create',
            title,
            content,
            mem_type: dlg.querySelector<HTMLSelectElement>('[data-cm-type]')?.value || 'manual',
            scope: dlg.querySelector<HTMLSelectElement>('[data-cm-scope]')?.value || 'project',
            project: dlg.querySelector<HTMLInputElement>('[data-cm-proj]')?.value.trim() || 'global',
            topic_key: dlg.querySelector<HTMLInputElement>('[data-cm-topic]')?.value.trim() || undefined,
          });
          if (!res.ok) throw new Error(res.message || '创建失败');
          this.toast.show(res.message || '已创建记忆', 'success');
          await Promise.all([this.loadOverview(), this.loadMemories()]);
        } catch (err) {
          if (errEl) {
            errEl.innerHTML = `<div class="banner banner-danger" style="margin:0;">${escapeHtml(
              err instanceof Error ? err.message : String(err),
            )}</div>`;
          }
          return true;
        }
      },
    });
  }

  private confirmForgetMemory(detail: MemoryDetail): void {
    this.modal.open({
      title: '彻底遗忘记忆',
      icon: ICONS.warning,
      bodyHtml: `
        <p style="margin:0;">确定彻底遗忘 <span class="mono">#${detail.id}</span>（${escapeHtml(
          detail.title,
        )}）吗？</p>
        <p style="margin:0;" class="muted">将跨存储清除 <span class="mono">engram.db</span>、<span class="mono">state.db</span> 及关联 <span class="mono">rollout_summaries/</span> 文件，<strong>无法恢复</strong>。</p>
      `,
      actions: [
        { id: 'cancel', label: '取消' },
        { id: 'forget', label: '确认彻底遗忘', variant: 'danger' },
      ],
      onAction: async (choice) => {
        if (choice !== 'forget') return;
        try {
          const res = await this.bridge.mutateMemory({ action: 'forget', ids: [detail.id] });
          this.toast.show(res.message || '已执行彻底遗忘', res.ok ? 'success' : 'warning', 4500);
          if (res.ok) this.drawer.close();
          await Promise.all([this.loadOverview(), this.loadMemories(), this.loadOps()]);
        } catch (err) {
          this.toast.show(err instanceof Error ? err.message : String(err), 'error', 5000);
        }
      },
    });
  }

  private confirmResetScope(scope: string): void {
    this.modal.open({
      title: `重置作用域：${scope}`,
      icon: ICONS.warning,
      bodyHtml: `
        <p style="margin:0;">确定重置作用域 <span class="mono">${escapeHtml(scope)}</span> 吗？</p>
        <p style="margin:0;" class="muted">将清空该作用域的 <span class="mono">MEMORY.md</span>、<span class="mono">memory_summary.md</span>、<span class="mono">rollout_summaries/</span>、<span class="mono">stage1_outputs</span>、会话水位及对应 Engram 归档，<strong>无法恢复</strong>。</p>
      `,
      actions: [
        { id: 'cancel', label: '取消' },
        { id: 'reset', label: '确认重置', variant: 'danger' },
      ],
      onAction: async (choice) => {
        if (choice !== 'reset') return;
        try {
          const res = await this.bridge.mutateHandbook({ action: 'reset_scope', scope });
          this.toast.show(res.message, res.ok ? 'success' : 'warning', 4500);
          await Promise.all([this.loadHandbooks('global'), this.loadOverview(), this.loadOps()]);
        } catch (err) {
          this.toast.show(err instanceof Error ? err.message : String(err), 'error', 5000);
        }
      },
    });
  }

  private async loadOverview(): Promise<void> {
    const reqSeq = ++this.overviewRequestSeq;
    try {
      const ov = await this.bridge.getOverview();
      if (reqSeq !== this.overviewRequestSeq) return;
      this.overview = ov;
      this.setStatus('ready', `${formatNumber(ov.active_memories)} 条有效记忆`);
      if (this.activeTab === 'overview') this.renderActiveTab();
    } catch (err) {
      if (reqSeq !== this.overviewRequestSeq) return;
      const msg = err instanceof Error ? err.message : String(err);
      this.setStatus('error', '概览加载失败');
      this.toast.show(`获取概览失败：${msg}`, 'error');
    }
  }

  private async loadMemories(): Promise<void> {
    const reqSeq = ++this.listRequestSeq;
    this.listLoading = true;
    this.listError = null;
    if (this.activeTab === 'overview') this.renderActiveTab();

    try {
      const res = await this.bridge.listMemories({
        query: this.filter.query,
        project: this.filter.project || undefined,
        mem_type: this.filter.mem_type || undefined,
        important_only: this.filter.important_only || undefined,
        deleted_only: this.filter.deleted_only || undefined,
        sort_by: this.filter.sort_by,
        limit: this.filter.limit,
        offset: this.filter.offset,
      });
      if (reqSeq !== this.listRequestSeq) return;
      if (res.items.length === 0 && res.total > 0 && this.filter.offset > 0) {
        const lastValidOffset = Math.max(
          0,
          Math.floor((res.total - 1) / Math.max(1, this.filter.limit)) * this.filter.limit,
        );
        if (lastValidOffset !== this.filter.offset) {
          this.filter.offset = lastValidOffset;
          void this.loadMemories();
          return;
        }
      }
      this.listResponse = res;
      this.listLoading = false;
      if (this.overview && this.statusMode !== 'ready') {
        this.setStatus('ready', `${formatNumber(this.overview.active_memories)} 条有效记忆`);
      } else if (!this.overview) {
        this.setStatus('ready', `${formatNumber(res.total)} 条记录`);
      }
      if (this.activeTab === 'overview') this.renderActiveTab();
    } catch (err) {
      if (reqSeq !== this.listRequestSeq) return;
      this.listLoading = false;
      this.listError = err instanceof Error ? err.message : String(err);
      if (this.activeTab === 'overview') this.renderActiveTab();
    }
  }

  private async openMemoryDrawer(id: number): Promise<void> {
    this.drawer.setLoading(`记忆 #${id}`);
    try {
      const detail = await this.bridge.getMemoryDetail(id);
      this.drawer.openMemory(detail);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.drawer.setError(`记忆 #${id}`, msg);
    }
  }

  private async openRolloutDrawer(relPath: string): Promise<void> {
    const filename = relPath.split('/').pop() || relPath;
    this.drawer.setLoading(filename);
    try {
      const detail = await this.bridge.getRolloutDetail(relPath);
      this.drawer.openRollout(detail);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.drawer.setError(filename, msg);
    }
  }

  private async handlePinToggle(id: number, pin: boolean): Promise<void> {
    try {
      const res = await this.bridge.mutateMemory({
        action: pin ? 'pin' : 'unpin',
        ids: [id],
      });
      if (!res.ok) {
        this.toast.show(res.message || '置顶状态更新失败', 'warning');
        return;
      }
      this.toast.show(pin ? `已置顶记忆 #${id}` : `已取消置顶记忆 #${id}`, 'success');
      await Promise.all([this.loadOverview(), this.loadMemories(), this.refreshDrawerIfMemory(id)]);
    } catch (err) {
      this.toast.show(err instanceof Error ? err.message : String(err), 'error');
    }
  }

  private async executeBatchPin(ids: number[], pin: boolean): Promise<void> {
    try {
      const res = await this.bridge.mutateMemory({
        action: pin ? 'pin' : 'unpin',
        ids,
      });
      if (!res.ok) {
        this.toast.show(res.message || '批量置顶操作失败', 'warning');
        return;
      }
      this.toast.show(
        pin ? `已批量置顶 ${res.affected} 条记忆` : `已批量取消置顶 ${res.affected} 条记忆`,
        'success',
      );
      this.selectedIds.clear();
      await Promise.all([this.loadOverview(), this.loadMemories()]);
    } catch (err) {
      this.toast.show(err instanceof Error ? err.message : String(err), 'error');
    }
  }

  private requestSoftDelete(items: MemoryListItem[]): void {
    if (items.length === 0) return;
    const pinnedItems = items.filter((it) => it.pinned);
    if (pinnedItems.length > 0) {
      this.openPinnedGuardDialog(
        items.length > 1 ? 'batch_soft_delete' : 'soft_delete',
        items.map((it) => it.id),
        pinnedItems.map((it) => it.id),
        pinnedItems,
      );
      return;
    }
    void this.executeDelete(
      items.length > 1 ? 'batch_soft_delete' : 'soft_delete',
      items.map((it) => it.id),
      false,
      items,
    );
  }

  private confirmHardDelete(items: MemoryListItem[]): void {
    if (items.length === 0) return;
    const ids = items.map((it) => it.id);
    const previewList = items
      .slice(0, 5)
      .map((it) => `<li><span class="mono">#${it.id}</span> ${escapeHtml(it.title)}</li>`)
      .join('');
    const more = items.length > 5 ? `<li>… 其余 ${items.length - 5} 条</li>` : '';

    this.modal.open({
      title: '永久清空记忆',
      icon: ICONS.warning,
      bodyHtml: `
        <p style="margin:0;">确定要永久删除以下 <strong>${items.length}</strong> 条记忆吗？此操作将直接从 <span class="mono">engram.db</span> 移除记录与全文索引，<strong>无法恢复</strong>。</p>
        <ul class="md-list" style="margin:0;">${previewList}${more}</ul>
      `,
      actions: [
        { id: 'cancel', label: '取消' },
        { id: 'confirm', label: '确认永久清空', variant: 'danger' },
      ],
      onAction: async (actionId) => {
        if (actionId === 'confirm') {
          await this.executeDelete('hard_delete', ids, false, items);
        }
      },
    });
  }

  private async executeDelete(
    action: 'soft_delete' | 'batch_soft_delete' | 'hard_delete',
    ids: number[],
    forcePinned: boolean,
    knownItems: MemoryListItem[] = [],
  ): Promise<void> {
    try {
      const res = await this.bridge.mutateMemory({
        action,
        ids,
        force_pinned: forcePinned ? true : undefined,
      });

      if (!res.ok) {
        if (res.pinned_blocked_ids && res.pinned_blocked_ids.length > 0) {
          this.openPinnedGuardDialog(action, ids, res.pinned_blocked_ids, knownItems, res.message);
          return;
        }
        this.toast.show(res.message || '删除操作未完成', 'warning');
        return;
      }

      const verb = action === 'hard_delete' ? '已永久清空' : '已移入回收站';
      this.toast.show(`${verb} ${res.affected} 条记忆`, 'success');
      for (const id of ids) {
        this.selectedIds.delete(id);
      }
      const ds = this.drawer.getState();
      if (ds.kind === 'memory' && ids.includes(ds.detail.id)) {
        if (action === 'hard_delete') {
          this.drawer.close();
        } else {
          await this.refreshDrawerIfMemory(ds.detail.id);
        }
      }
      await Promise.all([this.loadOverview(), this.loadMemories()]);
    } catch (err) {
      this.toast.show(err instanceof Error ? err.message : String(err), 'error');
    }
  }

  private openPinnedGuardDialog(
    action: 'soft_delete' | 'batch_soft_delete' | 'hard_delete',
    allIds: number[],
    blockedIds: number[],
    knownItems: MemoryListItem[],
    serverMsg?: string,
  ): void {
    const itemById = new Map(knownItems.map((it) => [it.id, it]));
    const blockedList = blockedIds
      .slice(0, 6)
      .map((id) => {
        const it = itemById.get(id);
        return `<li><span class="mono">#${id}</span> ${escapeHtml(it?.title || '已置顶记忆')}</li>`;
      })
      .join('');
    const extra = blockedIds.length > 6 ? `<li>… 其余 ${blockedIds.length - 6} 条已置顶</li>` : '';
    const isHard = action === 'hard_delete';

    this.modal.open({
      title: '已置顶记忆保护',
      icon: ICONS.warning,
      bodyHtml: `
        <p style="margin:0;">${escapeHtml(
          serverMsg || `选中的条目中包含 ${blockedIds.length} 条已置顶记忆，受防误删保护已拦截。`,
        )}</p>
        <ul class="md-list" style="margin:0;">${blockedList}${extra}</ul>
        <p style="margin:0;" class="muted">你可以先仅取消这些条目的置顶状态，或直接强制${
          isHard ? '永久清空' : '移入回收站'
        }。</p>
      `,
      actions: [
        { id: 'cancel', label: '取消' },
        { id: 'unpin', label: '先取消置顶', variant: 'warning' },
        { id: 'force', label: isHard ? '强制永久清空' : '强制移入回收站', variant: 'danger' },
      ],
      onAction: async (choice) => {
        if (choice === 'unpin') {
          const res = await this.bridge.mutateMemory({ action: 'unpin', ids: blockedIds });
          if (res.ok) {
            this.toast.show(`已取消置顶 ${res.affected} 条记忆`, 'success');
            const ds = this.drawer.getState();
            if (ds.kind === 'memory' && blockedIds.includes(ds.detail.id)) {
              await this.refreshDrawerIfMemory(ds.detail.id);
            }
            await Promise.all([this.loadOverview(), this.loadMemories()]);
          } else {
            this.toast.show(res.message || '取消置顶失败', 'warning');
          }
          return;
        }
        if (choice === 'force') {
          await this.executeDelete(action, allIds, true, knownItems);
        }
      },
    });
  }

  private async executeRestore(ids: number[]): Promise<void> {
    try {
      const res = await this.bridge.mutateMemory({ action: 'restore', ids });
      if (!res.ok) {
        this.toast.show(res.message || '恢复失败', 'warning');
        return;
      }
      this.toast.show(`已恢复 ${res.affected} 条记忆`, 'success');
      for (const id of ids) {
        this.selectedIds.delete(id);
      }
      const ds = this.drawer.getState();
      if (ds.kind === 'memory' && ids.includes(ds.detail.id)) {
        await this.refreshDrawerIfMemory(ds.detail.id);
      }
      await Promise.all([this.loadOverview(), this.loadMemories()]);
    } catch (err) {
      this.toast.show(err instanceof Error ? err.message : String(err), 'error');
    }
  }

  private async refreshDrawerIfMemory(id: number): Promise<void> {
    const ds = this.drawer.getState();
    if (ds.kind === 'memory' && ds.detail.id === id) {
      try {
        const fresh: MemoryDetail = await this.bridge.getMemoryDetail(id);
        this.drawer.openMemory(fresh);
      } catch {
        // ignore if already removed
      }
    }
  }

  private async loadHandbooks(scope?: string): Promise<void> {
    this.handbooksLoading = true;
    this.handbooksError = null;
    if (this.activeTab === 'handbooks') this.renderActiveTab();

    try {
      const res = await this.bridge.getHandbooks(scope);
      this.handbooks = res;
      this.selectedScope = res.selected_scope;
      if (res.ops) this.ops = res.ops;
      this.handbooksLoading = false;
      if (this.activeTab === 'handbooks') this.renderActiveTab();
    } catch (err) {
      this.handbooksLoading = false;
      this.handbooksError = err instanceof Error ? err.message : String(err);
      if (this.activeTab === 'handbooks') this.renderActiveTab();
    }
  }

  private confirmDeleteRollout(item: RolloutSummaryItem): void {
    const hasPaired = Boolean(item.paired_engram_topic);
    this.modal.open({
      title: '删除会话归档摘要',
      icon: ICONS.warning,
      bodyHtml: `
        <p style="margin:0;">确定删除归档文件 <span class="mono">${escapeHtml(item.rel_path)}</span> 吗？</p>
        <p style="margin:0;" class="muted">删除后将同步移除 <span class="mono">stage1_outputs</span> 记录，并在下次记忆整理时通过差异检查自动清理 <span class="mono">MEMORY.md</span> / <span class="mono">memory_summary.md</span> 中的关联引用。</p>
        <label class="checkbox-row">
          <input type="checkbox" data-del-paired ${hasPaired ? 'checked' : ''} />
          <div>
            <div><strong>同时软删 Engram 中配对的摘要</strong></div>
            <div class="muted" style="font-size:11.5px;">${
              hasPaired
                ? `配对 topic_key：<span class="mono">${escapeHtml(item.paired_engram_topic!)}</span>`
                : '当前文件未检测到显式配对 topic_key，勾选后仍会按规则尝试匹配软删。'
            }</div>
          </div>
        </label>
      `,
      actions: [
        { id: 'cancel', label: '取消' },
        { id: 'delete', label: '确认删除', variant: 'danger' },
      ],
      onAction: async (choice, dialogEl) => {
        if (choice !== 'delete') return;
        const cb = dialogEl.querySelector<HTMLInputElement>('[data-del-paired]');
        const alsoSoftDelete = Boolean(cb?.checked);
        try {
          const res = await this.bridge.mutateHandbook({
            action: 'delete_rollout',
            rel_path: item.rel_path,
            also_soft_delete_engram: alsoSoftDelete,
          });
          if (!res.ok) {
            this.toast.show(res.message || '删除归档失败', 'warning');
            return;
          }
          const ds = this.drawer.getState();
          if (ds.kind === 'rollout' && (ds.detail as RolloutDetail).rel_path === item.rel_path) {
            this.drawer.close();
          }
          const extraEngram =
            res.engram_soft_deleted > 0 ? `，并软删 ${res.engram_soft_deleted} 条配对 Engram 摘要` : '';
          const shaText = res.commit_sha ? ` (${res.commit_sha.slice(0, 7)})` : '';
          this.toast.show(`已删除 ${item.filename}${shaText}${extraEngram}`, 'success', 4500);
          await Promise.all([this.loadHandbooks(this.selectedScope), this.loadOverview()]);
        } catch (err) {
          this.toast.show(err instanceof Error ? err.message : String(err), 'error');
        }
      },
    });
  }

  private async loadConfig(resetDraft = false): Promise<void> {
    this.configLoading = true;
    this.configError = null;
    if (this.activeTab === 'config') this.renderActiveTab();

    try {
      const res = await this.bridge.getConfig();
      this.configRes = res;
      if (resetDraft) {
        this.configTab.resetFromServer(res);
      }
      this.configLoading = false;
      if (this.activeTab === 'config') this.renderActiveTab();
    } catch (err) {
      this.configLoading = false;
      this.configError = err instanceof Error ? err.message : String(err);
      if (this.activeTab === 'config') this.renderActiveTab();
    }
  }

  private async saveConfig(cfg: ConfigData): Promise<void> {
    this.configSaving = true;
    if (this.activeTab === 'config') this.renderActiveTab();

    try {
      const res = await this.bridge.saveConfig(cfg);
      this.configRes = res;
      this.configTab.resetFromServer(res);
      this.configSaving = false;
      if (this.activeTab === 'config') this.renderActiveTab();
      this.toast.show(
        `配置已保存至 ${res.config_path}，下次 SessionStart 与 /consolidate-memory 立即生效`,
        'success',
        4500,
      );
      void this.loadOverview();
      void this.loadOps();
    } catch (err) {
      this.configSaving = false;
      if (this.activeTab === 'config') this.renderActiveTab();
      this.toast.show(`保存配置失败：${err instanceof Error ? err.message : String(err)}`, 'error', 5000);
    }
  }

  private async fetchGatewayModels(gatewayUrl: string, gatewayApiKeyEnv: string): Promise<void> {
    this.fetchingGatewayModels = true;
    if (this.activeTab === 'config') this.renderActiveTab();
    try {
      const res = await this.bridge.fetchGatewayModels({
        gateway_url: gatewayUrl,
        gateway_api_key_env: gatewayApiKeyEnv || undefined,
      });
      this.gatewayProbe = res;
      this.fetchingGatewayModels = false;
      if (this.activeTab === 'config') this.renderActiveTab();
      if (res.ok) {
        this.toast.show(
          `已连接网关 ${res.endpoint}（${res.latency_ms}ms），拉取到 ${res.models.length} 个可用模型`,
          'success',
          3600,
        );
      } else {
        this.toast.show(`网关连接失败：${res.error || '未知错误'}`, 'error', 5000);
      }
    } catch (err) {
      this.fetchingGatewayModels = false;
      this.gatewayProbe = {
        ok: false,
        endpoint: gatewayUrl,
        healthy: false,
        latency_ms: 0,
        models: [],
        error: err instanceof Error ? err.message : String(err),
      };
      if (this.activeTab === 'config') this.renderActiveTab();
      this.toast.show(`获取网关模型失败：${this.gatewayProbe.error}`, 'error', 5000);
    }
  }

  private async checkForUpdates(channel: UpdateChannel): Promise<void> {
    this.checkingUpdate = true;
    if (this.activeTab === 'config') this.renderActiveTab();
    try {
      const res = await this.bridge.checkUpdate({ channel, include_engram: true });
      this.updateCheck = res;
      this.checkingUpdate = false;
      if (this.activeTab === 'config') this.renderActiveTab();
      if (res.agy_memory.error) {
        this.toast.show(`检查更新失败：${res.agy_memory.error}`, 'warning', 4500);
      } else if (res.agy_memory.update_available) {
        this.toast.show(`发现 agy-memory 新版本 ${res.agy_memory.latest_tag || res.agy_memory.latest_version}`, 'info', 4500);
      } else {
        this.toast.show('agy-memory 当前已是最新版本', 'success', 2600);
      }
    } catch (err) {
      this.checkingUpdate = false;
      if (this.activeTab === 'config') this.renderActiveTab();
      this.toast.show(`检查更新失败：${err instanceof Error ? err.message : String(err)}`, 'error', 5000);
    }
  }

  private async applyUpdate(target: 'agy_memory' | 'engram', channel: UpdateChannel): Promise<void> {
    this.updatingTarget = target;
    if (this.activeTab === 'config') this.renderActiveTab();
    try {
      const res = await this.bridge.applyUpdate({ target, channel });
      this.updatingTarget = null;
      if (this.activeTab === 'config') this.renderActiveTab();
      this.toast.show(res.message, res.ok ? 'success' : 'error', 5500);
      if (res.ok && res.updated) {
        void this.checkForUpdates(channel);
        if (target === 'agy_memory') {
          void this.loadConfig(false);
        }
      }
    } catch (err) {
      this.updatingTarget = null;
      if (this.activeTab === 'config') this.renderActiveTab();
      this.toast.show(`更新失败：${err instanceof Error ? err.message : String(err)}`, 'error', 5500);
    }
  }

  private async restartServer(): Promise<void> {
    this.restartingServer = true;
    if (this.activeTab === 'config') this.renderActiveTab();
    try {
      const res = await this.bridge.restartServer();
      if (!res.ok) {
        this.restartingServer = false;
        if (this.activeTab === 'config') this.renderActiveTab();
        this.toast.show(res.message || '重启后端服务失败', 'error', 5000);
        return;
      }
      await new Promise((resolve) => window.setTimeout(resolve, 400));
      await this.loadConfig(false);
      this.restartingServer = false;
      if (this.activeTab === 'config') this.renderActiveTab();
      const ver = this.configRes?.runtime?.running_version ?? res.running_version;
      this.toast.show(
        `已原地热重启后端服务 (v${ver})。若界面或工具列表有更新，请重开面板或刷新插件。`,
        'success',
        5500,
      );
    } catch (err) {
      this.restartingServer = false;
      if (this.activeTab === 'config') this.renderActiveTab();
      this.toast.show(`重启失败：${err instanceof Error ? err.message : String(err)}`, 'error', 5500);
    }
  }
}

const appRoot = document.getElementById('app');
if (appRoot) {
  new AgyMemoryApp().start(appRoot);
}
