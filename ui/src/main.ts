import './styles.css';
import { MemoryApiBridge } from './api';
import { DrawerView } from './components/drawer';
import { ModalManager } from './components/modal';
import { ToastManager } from './components/toast';
import { ConfigTabView } from './tabs/config';
import { HandbooksTabView } from './tabs/handbooks';
import { ImportTabView, type ImportFilterState } from './tabs/import';
import { OverviewTabView, type OverviewFilterState } from './tabs/overview';
import type {
  ActiveTab,
  ConfigData,
  ConfigResponse,
  ExternalScanReport,
  ExternalSessionItem,
  ExternalSessionPreview,
  ExternalSourceKind,
  GatewayProbeResult,
  HandbooksResponse,
  ListMemoriesResponse,
  MemoryDetail,
  MemoryListItem,
  OpsStatus,
  OverviewData,
  ProjectScopeMapping,
  RolloutDetail,
  RolloutSummaryItem,
  TriggerExternalImportParams,
  UpdateChannel,
  UpdateCheckResult,
} from './types';
import { escapeHtml, formatNumber, ICONS } from './utils';

function normalizeEngramProjectName(raw: string): string {
  let out = '';
  for (const ch of raw.trim().toLowerCase()) {
    if ((ch === '-' || ch === '_') && out.endsWith(ch)) continue;
    out += ch;
  }
  return out;
}

class AgyMemoryApp {
  private readonly bridge = new MemoryApiBridge();
  private readonly toast = new ToastManager();
  private readonly modal = new ModalManager();
  private readonly drawer: DrawerView;
  private readonly overviewTab: OverviewTabView;
  private handbooksTabInstance: HandbooksTabView | null = null;
  private importTabInstance: ImportTabView | null = null;
  private configTabInstance: ConfigTabView | null = null;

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

  // Tab 3 state (Import)
  private importReport: ExternalScanReport | null = null;
  private importLoading = false;
  private importError: string | null = null;
  private importRequestSeq = 0;
  private importSearchTimer: number | null = null;
  private triggeringImport = false;
  private selectedExternalIds = new Set<string>();
  private importFilter: ImportFilterState = {
    source: '',
    days: 30,
    status_filter: 'pending',
    target_repo: '',
    query: '',
    include_archived: false,
    batch_limit: 20,
    limit: 50,
    offset: 0,
  };

  // Tab 4 state (Config)
  private configRes: ConfigResponse | null = null;
  private configLoading = false;
  private configSaving = false;
  private configError: string | null = null;
  private gatewayProbe: GatewayProbeResult | null = null;
  private fetchingGatewayModels = false;
  private updateCheck: UpdateCheckResult | null = null;
  private updateFeedback: { ok: boolean; target: 'agy_memory' | 'engram'; message: string } | null = null;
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
      onImportExternalSession: (detail: ExternalSessionPreview) => {
        void this.triggerExternalImport({
          sources: [detail.source_kind],
          session_ids: [detail.conversation_id],
          limit: 1,
          all_repos: true,
          include_archived:
            detail.source_kind === 'codex' || this.importFilter.include_archived
              ? true
              : undefined,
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
      onClearProjectMemory: (engramProject) => {
        this.confirmClearProjectMemory(engramProject);
      },
      onTriggerConsolidate: () => {
        void this.triggerConsolidate();
      },
      onReleaseLease: (runId) => {
        void this.releaseLease(runId);
      },
    });
  }

  private getHandbooksTab(): HandbooksTabView {
    if (!this.handbooksTabInstance) {
      this.handbooksTabInstance = new HandbooksTabView({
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
    }
    return this.handbooksTabInstance;
  }

  private getImportTab(): ImportTabView {
    if (!this.importTabInstance) {
      this.importTabInstance = new ImportTabView({
        onFilterChange: (patch, resetOffset = true) => {
          this.importFilter = {
            ...this.importFilter,
            ...patch,
            offset: resetOffset ? 0 : patch.offset ?? this.importFilter.offset,
          };
          const onlyBatchLimit =
            Object.keys(patch).length === 1 && patch.batch_limit !== undefined;
          this.renderActiveTab();
          if (!onlyBatchLimit) {
            void this.loadExternalSessions();
          }
        },
        onQueryInput: (query) => {
          this.importFilter.query = query;
          this.importFilter.offset = 0;
          if (this.importSearchTimer !== null) {
            window.clearTimeout(this.importSearchTimer);
          }
          this.importSearchTimer = window.setTimeout(() => {
            this.importSearchTimer = null;
            void this.loadExternalSessions();
          }, 280);
        },
        onPageChange: (nextOffset) => {
          this.importFilter.offset = nextOffset;
          void this.loadExternalSessions();
        },
        onToggleSelect: (conversationId, checked) => {
          if (checked) this.selectedExternalIds.add(conversationId);
          else this.selectedExternalIds.delete(conversationId);
          this.renderActiveTab();
        },
        onToggleSelectAll: (conversationIds, checked) => {
          for (const id of conversationIds) {
            if (checked) this.selectedExternalIds.add(id);
            else this.selectedExternalIds.delete(id);
          }
          this.renderActiveTab();
        },
        onClearSelection: () => {
          this.selectedExternalIds.clear();
          this.renderActiveTab();
        },
        onPreviewSession: (item) => {
          void this.openExternalSessionDrawer(item);
        },
        onImportSelected: (sessionIds) => {
          const derivedSources = new Set<ExternalSourceKind>();
          for (const id of sessionIds) {
            if (id.startsWith('claude-')) derivedSources.add('claude_code');
            else if (id.startsWith('dsh-')) derivedSources.add('dsh');
            else if (id.startsWith('codex-')) derivedSources.add('codex');
          }
          const hasCodex = derivedSources.has('codex');
          void this.triggerExternalImport({
            sources: derivedSources.size > 0 ? Array.from(derivedSources) : undefined,
            session_ids: sessionIds,
            limit: Math.max(1, Math.min(200, sessionIds.length)),
            all_repos: true,
            include_archived:
              this.importFilter.include_archived || hasCodex ? true : undefined,
          });
        },
        onImportBatch: () => {
          void this.triggerExternalImport({
            sources: this.importFilter.source ? [this.importFilter.source] : undefined,
            target_repo: this.importFilter.target_repo || undefined,
            days: this.importFilter.days,
            limit: this.importFilter.batch_limit,
            all_repos: !this.importFilter.target_repo,
            include_archived: this.importFilter.include_archived || undefined,
          });
        },
        onReleaseLease: (runId) => {
          void this.releaseLease(runId);
        },
        onOpenConfigExternal: () => {
          this.switchTab('config');
        },
      });
    }
    return this.importTabInstance;
  }

  private getConfigTab(): ConfigTabView {
    if (!this.configTabInstance) {
      this.configTabInstance = new ConfigTabView({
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
    return this.configTabInstance;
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
      onInitialOverview: (overview, initialMemories, initialOps, fromLateToolResult) => {
        if (fromLateToolResult && (this.overview || this.userFiltered)) {
          return;
        }
        ++this.overviewRequestSeq;
        this.overview = overview;
        if (initialOps && (!fromLateToolResult || !this.ops)) {
          this.ops = initialOps;
          if (initialOps.active_lease) {
            this.awaitingLeaseStart = false;
            this.trackedLeaseRunId = initialOps.active_lease.run_id;
            this.scheduleOpsPoll(3000);
          }
        }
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
        if (!this.ops) {
          void this.loadOps();
        }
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
              <span class="brand-mark" aria-hidden="true">${ICONS.brandMark}</span>
              <span class="brand-name">agy-memory</span>
            </div>
            <nav class="tabs" role="tablist" aria-label="记忆典册导航">
              <button type="button" class="tab-btn active" role="tab" aria-selected="true" data-tab="overview">总览</button>
              <button type="button" class="tab-btn" role="tab" aria-selected="false" data-tab="handbooks">双层手册</button>
              <button type="button" class="tab-btn" role="tab" aria-selected="false" data-tab="import">会话导入</button>
              <button type="button" class="tab-btn" role="tab" aria-selected="false" data-tab="config">设置</button>
            </nav>
          </div>
          <div class="topbar-right">
            <span class="status-readout">
              <span class="status-dot loading" data-status-dot></span>
              <span data-status-label>连接中…</span>
            </span>
            <button type="button" class="btn btn-sm" data-refresh-btn title="刷新当前页签">
              <span class="inline-icon" data-refresh-icon>${ICONS.refresh}</span>
              <span>刷新</span>
            </button>
          </div>
        </header>

        <main class="main-content" data-tab-content></main>
        <div data-drawer-host></div>
        <div data-modal-host></div>
        <div class="toast-container" data-toast-host aria-live="polite"></div>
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
    } else if (tab === 'import') {
      if (!this.ops) void this.loadOps();
      if (!this.importReport && !this.importLoading) {
        void this.loadExternalSessions();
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
      this.getHandbooksTab().mount(this.tabContentEl, {
        data: this.handbooks,
        loading: this.handbooksLoading,
        error: this.handbooksError,
      });
      return;
    }

    if (this.activeTab === 'import') {
      this.getImportTab().mount(this.tabContentEl, {
        report: this.importReport,
        ops: this.ops,
        loading: this.importLoading,
        error: this.importError,
        triggeringImport: this.triggeringImport,
        awaitingLeaseStart: this.awaitingLeaseStart,
        releasingLease: this.releasingLease,
        filter: this.importFilter,
        selectedIds: this.selectedExternalIds,
      });
      return;
    }

    this.getConfigTab().mount(this.tabContentEl, {
      data: this.configRes,
      loading: this.configLoading,
      saving: this.configSaving,
      error: this.configError,
      gatewayProbe: this.gatewayProbe,
      fetchingGatewayModels: this.fetchingGatewayModels,
      updateCheck: this.updateCheck,
      updateFeedback: this.updateFeedback,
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
      } else if (this.activeTab === 'import') {
        await Promise.all([this.loadOps(), this.loadExternalSessions()]);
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
    if (this.activeTab === 'import' || this.importReport) {
      tasks.push(this.loadExternalSessions());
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

      if (this.activeTab === 'overview' || this.activeTab === 'import') this.renderActiveTab();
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
      if (this.activeTab === 'overview' || this.activeTab === 'import') this.renderActiveTab();
    }
  }

  private async loadExternalSessions(): Promise<void> {
    const reqSeq = ++this.importRequestSeq;
    this.importLoading = true;
    this.importError = null;
    if (this.activeTab === 'import') this.renderActiveTab();

    try {
      const report = await this.bridge.scanExternalSessions({
        sources: this.importFilter.source ? [this.importFilter.source] : undefined,
        days: this.importFilter.days,
        target_repo: this.importFilter.target_repo || undefined,
        status_filter: this.importFilter.status_filter,
        query: this.importFilter.query,
        include_archived: this.importFilter.include_archived || undefined,
        limit: this.importFilter.limit,
        offset: this.importFilter.offset,
      });
      if (reqSeq !== this.importRequestSeq) return;
      this.importReport = report;
      this.importLoading = false;
      if (this.activeTab === 'import') this.renderActiveTab();
    } catch (err) {
      if (reqSeq !== this.importRequestSeq) return;
      this.importLoading = false;
      this.importError = err instanceof Error ? err.message : String(err);
      if (this.activeTab === 'import') this.renderActiveTab();
    }
  }

  private async openExternalSessionDrawer(item: ExternalSessionItem): Promise<void> {
    this.drawer.setLoading(item.title || item.conversation_id);
    try {
      const preview = await this.bridge.previewExternalSession(
        item.source_kind,
        item.source_path,
        16,
      );
      this.drawer.openExternalSession(preview);
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      this.drawer.setError(item.title || item.conversation_id, msg);
    }
  }

  private async triggerExternalImport(params: TriggerExternalImportParams): Promise<void> {
    this.triggeringImport = true;
    if (this.activeTab === 'import') this.renderActiveTab();
    try {
      const res = await this.bridge.triggerExternalImport(params);
      this.toast.show(res.message, res.started ? 'success' : 'warning', 4500);
      if (res.started) {
        if (params.session_ids && params.session_ids.length > 0) {
          for (const id of params.session_ids) {
            this.selectedExternalIds.delete(id);
          }
          const ds = this.drawer.getState();
          if (ds.kind === 'external_session') {
            this.drawer.close();
          }
        }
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
      this.triggeringImport = false;
      if (this.activeTab === 'import') this.renderActiveTab();
    }
  }

  private confirmForgetMemory(detail: MemoryDetail): void {
    this.modal.open({
      title: '彻底遗忘记忆',
      icon: ICONS.warning,
      bodyHtml: `
        <p>确定彻底遗忘 <span class="mono">#${detail.id}</span>（${escapeHtml(detail.title)}）？</p>
        <p class="muted">将跨存储清除 <span class="mono">engram.db</span>、<span class="mono">state.db</span> 及关联 <span class="mono">rollout_summaries/</span> 文件，<strong>无法恢复</strong>。</p>
      `,
      actions: [
        { id: 'cancel', label: '取消' },
        { id: 'forget', label: '彻底遗忘', variant: 'danger' },
      ],
      onAction: async (choice) => {
        if (choice !== 'forget') return;
        try {
          const res = await this.bridge.mutateMemory({ action: 'forget', ids: [detail.id] });
          this.toast.show(res.message || '已彻底遗忘', res.ok ? 'success' : 'warning', 4500);
          if (res.ok) this.drawer.close();
          await Promise.all([this.loadOverview(), this.loadMemories(), this.loadOps()]);
        } catch (err) {
          this.toast.show(err instanceof Error ? err.message : String(err), 'error', 5000);
        }
      },
    });
  }

  private resolveProjectScopesForEngramProject(engramProject: string): ProjectScopeMapping[] {
    const trimmed = engramProject.trim();
    if (!trimmed) return [];
    const normTarget = normalizeEngramProjectName(trimmed);
    const seen = new Set<string>();
    const out: ProjectScopeMapping[] = [];

    const pushUnique = (item: ProjectScopeMapping) => {
      if (!item.repo_id || item.repo_id === 'global' || seen.has(item.repo_id)) return;
      seen.add(item.repo_id);
      out.push(item);
    };

    const explicitMappings = this.overview?.project_scopes;
    if (Array.isArray(explicitMappings) && explicitMappings.length > 0) {
      const exact = explicitMappings.filter((m) => m.engram_project === trimmed || m.repo_id === trimmed);
      if (exact.length > 0) {
        exact.forEach(pushUnique);
        return out;
      }
      const normMatches = explicitMappings.filter(
        (m) =>
          normalizeEngramProjectName(m.engram_project) === normTarget ||
          normalizeEngramProjectName(m.repo_id) === normTarget,
      );
      normMatches.forEach(pushUnique);
      return out;
    }

    // Graceful fallback when backend has not yet populated overview.project_scopes:
    // match project scopes from overview.summaries (and loaded handbooks.scopes).
    const candidates: Array<{ scope: string; label: string }> = [];
    for (const s of this.overview?.summaries ?? []) {
      if (s.scope !== 'global') candidates.push({ scope: s.scope, label: s.label || s.scope });
    }
    for (const s of this.handbooks?.scopes ?? []) {
      if (s.scope !== 'global' && !candidates.some((c) => c.scope === s.scope)) {
        candidates.push({ scope: s.scope, label: s.label || s.scope });
      }
    }
    for (const c of candidates) {
      const baseSlug = c.scope.split('__')[0] || c.scope;
      if (
        c.scope === trimmed ||
        c.scope.toLowerCase() === trimmed.toLowerCase() ||
        normalizeEngramProjectName(c.scope) === normTarget ||
        normalizeEngramProjectName(baseSlug) === normTarget
      ) {
        pushUnique({ engram_project: trimmed, repo_id: c.scope, label: c.label });
      }
    }
    return out;
  }

  private buildScopeClearBodyHtml(opts: {
    isGlobal: boolean;
    targetRepoId?: string;
    engramProject?: string;
    multipleMatches?: ProjectScopeMapping[];
    engramOnly?: boolean;
  }): string {
    if (opts.isGlobal) {
      return `
        <p>确定重置全局作用域 <span class="mono">global</span> 的全部记忆吗？</p>
        <ul class="md-list">
          <li>清空 <span class="mono">global/memory_summary.md</span> 与 <span class="mono">global/rollout_summaries/</span></li>
          <li>清除全局 <span class="mono">stage1_outputs</span>、<span class="mono">consolidation_runs</span> Engram 水位与冷却，以及对应 Engram 全局记忆</li>
          <li>重置跨项目全局信号提取水位，下次整理将重新提取跨项目信号</li>
        </ul>
        <p class="muted"><strong>不影响项目私有记忆与 Ad-hoc 笔记，操作不可恢复。</strong></p>
      `;
    }

    const headerHtml =
      opts.multipleMatches && opts.multipleMatches.length > 1
        ? `
          <p>检测到多个仓库作用域对应项目 <strong>${escapeHtml(
            opts.engramProject || '',
          )}</strong>，请选择要清除的精确作用域（<span class="mono">repo_id</span>）：</p>
          <div class="field-stack">
            <label class="field-label" for="clear-proj-scope-select">目标作用域 (repo_id)</label>
            <select id="clear-proj-scope-select" class="select-input mono" data-clear-proj-scope>
              ${opts.multipleMatches
                .map(
                  (m) =>
                    `<option value="${escapeHtml(m.repo_id)}">${escapeHtml(m.repo_id)}${
                      m.label && m.label !== m.repo_id ? ` (${escapeHtml(m.label)})` : ''
                    }</option>`,
                )
                .join('')}
            </select>
          </div>
        `
        : opts.engramOnly
          ? `<p>确定清除项目 <strong>${escapeHtml(
              opts.engramProject || opts.targetRepoId || '',
            )}</strong>（目标作用域 <span class="mono">${escapeHtml(
              opts.targetRepoId || '',
            )}</span>；当前尚无本地手册目录，将清理对应状态与 Engram 项目记忆）吗？</p>`
          : opts.engramProject && opts.targetRepoId && opts.engramProject !== opts.targetRepoId
            ? `<p>确定清除项目 <strong>${escapeHtml(
                opts.engramProject,
              )}</strong>（作用域 <span class="mono">${escapeHtml(opts.targetRepoId)}</span>）的全部记忆吗？</p>`
            : `<p>确定清除作用域 <span class="mono">${escapeHtml(
                opts.targetRepoId || '',
              )}</span> 的全部项目记忆吗？</p>`;

    return `
      ${headerHtml}
      <ul class="md-list">
        <li>该项目 <span class="mono">memory_summary.md</span> 与 <span class="mono">rollout_summaries/</span></li>
        <li>该项目 <span class="mono">stage1_outputs</span> 与会话水位（<span class="mono">sessions</span>）</li>
        <li>对应的 <span class="mono">consolidation_runs</span> Engram 水位与自动整理冷却</li>
        <li>对应的 Engram 项目记忆</li>
      </ul>
      <p class="muted"><strong>不影响 <span class="mono">global</span> 全局记忆与 Ad-hoc 笔记，操作不可恢复。</strong></p>
    `;
  }

  private async executeScopeReset(targetRepoId: string): Promise<void> {
    try {
      const res = await this.bridge.mutateHandbook({ action: 'reset_scope', scope: targetRepoId });
      this.toast.show(
        res.message || (targetRepoId === 'global' ? '已重置全局记忆' : `已清除项目记忆 (${targetRepoId})`),
        res.ok ? 'success' : 'warning',
        4500,
      );
      if (res.ok) {
        if (targetRepoId !== 'global' && this.selectedScope === targetRepoId) {
          this.selectedScope = 'global';
        }
        this.selectedIds.clear();
      }
      const nextHandbookScope = this.selectedScope ?? 'global';
      const wasFilteredProject = this.filter.project;
      await this.loadOverview();
      if (
        res.ok &&
        wasFilteredProject &&
        this.overview &&
        !this.overview.projects.some((p) => p.name === wasFilteredProject)
      ) {
        this.filter = { ...this.filter, project: '', offset: 0 };
      }
      await Promise.all([
        this.loadMemories(),
        this.loadHandbooks(nextHandbookScope),
        this.loadOps(),
      ]);
    } catch (err) {
      this.toast.show(err instanceof Error ? err.message : String(err), 'error', 5000);
    }
  }

  private confirmClearProjectMemory(engramProject: string): void {
    const trimmed = engramProject.trim();
    if (!trimmed) return;
    if (trimmed === 'global') {
      this.confirmResetScope('global');
      return;
    }

    const matches = this.resolveProjectScopesForEngramProject(trimmed);
    if (matches.length > 1) {
      this.modal.open({
        title: `清除该项目记忆：${trimmed}`,
        icon: ICONS.warning,
        bodyHtml: this.buildScopeClearBodyHtml({
          isGlobal: false,
          engramProject: trimmed,
          multipleMatches: matches,
        }),
        actions: [
          { id: 'cancel', label: '取消' },
          { id: 'confirm_clear', label: '确认清除', variant: 'danger' },
        ],
        onAction: async (choice, dialogEl) => {
          if (choice !== 'confirm_clear') return;
          const sel = dialogEl.querySelector<HTMLSelectElement>('[data-clear-proj-scope]');
          const targetRepoId = sel?.value?.trim() || matches[0].repo_id;
          await this.executeScopeReset(targetRepoId);
        },
      });
      return;
    }

    if (matches.length === 1) {
      const m = matches[0];
      const titleLabel = m.label || trimmed;
      this.modal.open({
        title: `清除该项目记忆：${titleLabel}`,
        icon: ICONS.warning,
        bodyHtml: this.buildScopeClearBodyHtml({
          isGlobal: false,
          engramProject: trimmed,
          targetRepoId: m.repo_id,
        }),
        actions: [
          { id: 'cancel', label: '取消' },
          { id: 'confirm_clear', label: '确认清除', variant: 'danger' },
        ],
        onAction: async (choice) => {
          if (choice !== 'confirm_clear') return;
          await this.executeScopeReset(m.repo_id);
        },
      });
      return;
    }

    // Engram-only project (no local handbook directory yet)
    this.modal.open({
      title: `清除该项目记忆：${trimmed}`,
      icon: ICONS.warning,
      bodyHtml: this.buildScopeClearBodyHtml({
        isGlobal: false,
        engramProject: trimmed,
        targetRepoId: trimmed,
        engramOnly: true,
      }),
      actions: [
        { id: 'cancel', label: '取消' },
        { id: 'confirm_clear', label: '确认清除', variant: 'danger' },
      ],
      onAction: async (choice) => {
        if (choice !== 'confirm_clear') return;
        await this.executeScopeReset(trimmed);
      },
    });
  }

  private confirmResetScope(scope: string): void {
    const isGlobal = scope === 'global';
    const scopeItem = this.handbooks?.scopes.find((s) => s.scope === scope);
    const label = scopeItem?.label || scope;
    this.modal.open({
      title: isGlobal ? '重置全局记忆' : `清除该项目记忆：${label}`,
      icon: ICONS.warning,
      bodyHtml: this.buildScopeClearBodyHtml({
        isGlobal,
        targetRepoId: scope,
      }),
      actions: [
        { id: 'cancel', label: '取消' },
        { id: 'confirm_clear', label: '确认清除', variant: 'danger' },
      ],
      onAction: async (choice) => {
        if (choice !== 'confirm_clear') return;
        await this.executeScopeReset(scope);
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
    const more = items.length > 5 ? `<li>其余 ${items.length - 5} 条</li>` : '';

    this.modal.open({
      title: '永久清空记忆',
      icon: ICONS.warning,
      bodyHtml: `
        <p>确定永久清空以下 <strong>${items.length}</strong> 条记忆？此操作会直接从 <span class="mono">engram.db</span> 移除记录与全文索引，<strong>无法恢复</strong>。</p>
        <ul class="md-list">${previewList}${more}</ul>
      `,
      actions: [
        { id: 'cancel', label: '取消' },
        { id: 'confirm', label: '永久清空', variant: 'danger' },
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
        <p>${escapeHtml(
          serverMsg || `选中的条目中包含 ${blockedIds.length} 条已置顶记忆，受防误删保护已拦截。`,
        )}</p>
        <ul class="md-list">${blockedList}${extra}</ul>
        <p class="muted">你可以先仅取消这些条目的置顶状态，或直接强制${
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
        <p>确定删除归档文件 <span class="mono">${escapeHtml(item.rel_path)}</span> 吗？</p>
        <p class="muted">删除后将同步移除 <span class="mono">stage1_outputs</span> 记录，并在下次记忆整理时通过差异检查自动清理 <span class="mono">memory_summary.md</span> 中的关联引用。</p>
        <label class="checkbox-row">
          <input type="checkbox" data-del-paired ${hasPaired ? 'checked' : ''} />
          <div>
            <div><strong>同时软删 Engram 中配对的摘要</strong></div>
            <div class="checkbox-hint">${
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
        this.getConfigTab().resetFromServer(res);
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
      this.getConfigTab().resetFromServer(res);
      this.configSaving = false;
      if (this.activeTab === 'config') this.renderActiveTab();
      this.toast.show(
        `配置已保存至 ${res.config_path}，下次 SessionStart 与 /consolidate-memory 立即生效`,
        'success',
        4500,
      );
      void this.loadOverview();
      void this.loadOps();
      if (this.importReport) {
        void this.loadExternalSessions();
      }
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
    this.updateFeedback = null;
    if (this.activeTab === 'config') this.renderActiveTab();
    try {
      const res = await this.bridge.applyUpdate({ target, channel });
      this.updatingTarget = null;
      this.updateFeedback = { ok: res.ok, target, message: res.message };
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
      const msg = `更新失败：${err instanceof Error ? err.message : String(err)}`;
      this.updateFeedback = { ok: false, target, message: msg };
      if (this.activeTab === 'config') this.renderActiveTab();
      this.toast.show(msg, 'error', 5500);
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
