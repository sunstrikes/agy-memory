import type {
  ListMemoriesResponse,
  MemoryListItem,
  MemorySortBy,
  OpsStatus,
  OverviewData,
  SummaryHealth,
} from '../types';
import {
  budgetTone,
  escapeHtml,
  formatBytes,
  formatLocalTime,
  formatNumber,
  formatRelativeTime,
  ICONS,
  pct,
  typeLabel,
  typeToneClass,
} from '../utils';

export interface OverviewFilterState {
  query: string;
  project: string;
  mem_type: string;
  important_only: boolean;
  deleted_only: boolean;
  sort_by: MemorySortBy;
  limit: number;
  offset: number;
}

export interface OverviewTabCallbacks {
  onFilterChange: (patch: Partial<OverviewFilterState>, resetOffset?: boolean) => void;
  onQueryInput: (query: string) => void;
  onPageChange: (nextOffset: number) => void;
  onToggleSelect: (id: number, checked: boolean) => void;
  onToggleSelectAll: (ids: number[], checked: boolean) => void;
  onClearSelection: () => void;
  onOpenMemoryDetail: (id: number) => void;
  onTogglePin: (item: MemoryListItem) => void;
  onSoftDelete: (items: MemoryListItem[]) => void;
  onRestore: (ids: number[]) => void;
  onHardDelete: (items: MemoryListItem[]) => void;
  onBatchPin: (ids: number[], pin: boolean) => void;
  onClearProjectMemory: (engramProject: string) => void;
  onTriggerConsolidate: () => void;
  onReleaseLease: (runId: string) => void;
}

export interface OverviewViewModel {
  overview: OverviewData | null;
  ops: OpsStatus | null;
  triggeringConsolidate: boolean;
  awaitingLeaseStart: boolean;
  releasingLease: boolean;
  list: ListMemoriesResponse | null;
  listLoading: boolean;
  listError: string | null;
  filter: OverviewFilterState;
  selectedIds: Set<number>;
}

function pickSummaryBars(summaries: SummaryHealth[]): SummaryHealth[] {
  if (!summaries || summaries.length === 0) return [];
  const globalSum = summaries.find((s) => s.scope === 'global');
  const projectSums = summaries.filter((s) => s.scope !== 'global');
  projectSums.sort((a, b) => {
    if (a.over_budget !== b.over_budget) return a.over_budget ? -1 : 1;
    const ratioA = a.max_tokens > 0 ? a.est_tokens / a.max_tokens : a.chars;
    const ratioB = b.max_tokens > 0 ? b.est_tokens / b.max_tokens : b.chars;
    return ratioB - ratioA;
  });
  const picked: SummaryHealth[] = [];
  if (globalSum) picked.push(globalSum);
  if (projectSums.length > 0) picked.push(projectSums[0]);
  return picked;
}

function formatDurationMs(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || ms < 0) return '—';
  return ms >= 1000 ? `${(ms / 1000).toFixed(1)}s` : `${ms}ms`;
}

export class OverviewTabView {
  private container: HTMLElement | null = null;
  private corpusEl: HTMLElement | null = null;
  private budgetEl: HTMLElement | null = null;
  private opsCellEl: HTMLElement | null = null;
  private opsPanelsEl: HTMLElement | null = null;
  private recalledEl: HTMLElement | null = null;
  private toolbarMetaEl: HTMLElement | null = null;
  private bulkEl: HTMLElement | null = null;
  private tableEl: HTMLElement | null = null;
  private searchInput: HTMLInputElement | null = null;
  private clearSearchBtn: HTMLButtonElement | null = null;
  private projectSelect: HTMLSelectElement | null = null;
  private clearProjectBtn: HTMLButtonElement | null = null;
  private typeSelect: HTMLSelectElement | null = null;
  private sortSelect: HTMLSelectElement | null = null;
  private importantBtn: HTMLButtonElement | null = null;
  private trashBtn: HTMLButtonElement | null = null;
  private callbacks: OverviewTabCallbacks;
  private currentProject = '';
  private currentItems: MemoryListItem[] = [];
  private currentItemById = new Map<number, MemoryListItem>();
  private currentPageIds: number[] = [];
  private currentSelectedIds: Set<number> = new Set();
  private currentHasPrev = false;
  private currentHasNext = false;
  private currentOffset = 0;
  private currentLimit = 25;
  private lastCorpusKey = '';
  private lastOpsKey = '';
  private lastVm: OverviewViewModel | null = null;
  private failedDrawerOpen = false;
  private lastRunErrorOpen = false;

  constructor(callbacks: OverviewTabCallbacks) {
    this.callbacks = callbacks;
  }

  mount(container: HTMLElement, vm: OverviewViewModel): void {
    this.container = container;
    this.lastCorpusKey = '';
    this.lastOpsKey = '';
    this.lastVm = null;
    this.container.innerHTML = `
      <section class="telemetry-deck" aria-label="记忆健康与整理控制台">
        <div class="telemetry-cell" data-ov-corpus></div>
        <div class="telemetry-cell" data-ov-budget></div>
        <div class="telemetry-cell" data-ov-ops></div>
      </section>
      <div data-ov-ops-panels></div>
      <div data-ov-recalled></div>
      <div class="toolbar" data-ov-toolbar>
        <div class="search-box">
          <span class="search-icon">${ICONS.search}</span>
          <input
            type="text"
            class="search-input"
            data-ov-search
            placeholder="搜索标题、正文或主题键…"
            autocomplete="off"
          />
          <button type="button" class="search-clear" data-ov-search-clear aria-label="清空搜索" style="display:none;">×</button>
        </div>
        <select class="select-input" data-ov-project aria-label="按项目筛选"></select>
        <button type="button" class="btn btn-danger" data-ov-clear-project style="display:none;" disabled>${ICONS.trash}清除该项目记忆</button>
        <select class="select-input" data-ov-type aria-label="按类型筛选"></select>
        <button type="button" class="filter-toggle" data-ov-important>${ICONS.star}<span>仅看重要</span></button>
        <button type="button" class="filter-toggle" data-ov-trash>${ICONS.trash}<span data-ov-trash-label>回收站 (0)</span></button>
        <span class="toolbar-spacer"></span>
        <select class="select-input" data-ov-sort aria-label="排序方式">
          <option value="usage">按召回次数</option>
          <option value="created">按存入时间</option>
          <option value="updated">按最近更新</option>
        </select>
      </div>
      <div data-ov-bulk></div>
      <div class="ledger-panel" data-ov-table></div>
    `;

    this.corpusEl = this.container.querySelector('[data-ov-corpus]');
    this.budgetEl = this.container.querySelector('[data-ov-budget]');
    this.opsCellEl = this.container.querySelector('[data-ov-ops]');
    this.opsPanelsEl = this.container.querySelector('[data-ov-ops-panels]');
    this.recalledEl = this.container.querySelector('[data-ov-recalled]');
    this.toolbarMetaEl = this.container.querySelector('[data-ov-trash-label]');
    this.bulkEl = this.container.querySelector('[data-ov-bulk]');
    this.tableEl = this.container.querySelector('[data-ov-table]');
    this.searchInput = this.container.querySelector('[data-ov-search]');
    this.clearSearchBtn = this.container.querySelector('[data-ov-search-clear]');
    this.projectSelect = this.container.querySelector('[data-ov-project]');
    this.clearProjectBtn = this.container.querySelector('[data-ov-clear-project]');
    this.typeSelect = this.container.querySelector('[data-ov-type]');
    this.sortSelect = this.container.querySelector('[data-ov-sort]');
    this.importantBtn = this.container.querySelector('[data-ov-important]');
    this.trashBtn = this.container.querySelector('[data-ov-trash]');

    this.searchInput?.addEventListener('input', () => {
      const val = this.searchInput?.value ?? '';
      if (this.clearSearchBtn) {
        this.clearSearchBtn.style.display = val ? 'inline-flex' : 'none';
      }
      this.callbacks.onQueryInput(val);
    });

    this.clearSearchBtn?.addEventListener('click', () => {
      if (this.searchInput) {
        this.searchInput.value = '';
        this.searchInput.focus();
      }
      if (this.clearSearchBtn) this.clearSearchBtn.style.display = 'none';
      this.callbacks.onQueryInput('');
    });

    this.projectSelect?.addEventListener('change', () => {
      this.callbacks.onFilterChange({ project: this.projectSelect?.value ?? '' }, true);
    });

    this.clearProjectBtn?.addEventListener('click', () => {
      const proj = this.currentProject.trim();
      if (proj) {
        this.callbacks.onClearProjectMemory(proj);
      }
    });

    this.typeSelect?.addEventListener('change', () => {
      this.callbacks.onFilterChange({ mem_type: this.typeSelect?.value ?? '' }, true);
    });

    this.sortSelect?.addEventListener('change', () => {
      const val = (this.sortSelect?.value ?? 'usage') as MemorySortBy;
      this.callbacks.onFilterChange({ sort_by: val }, true);
    });

    this.importantBtn?.addEventListener('click', () => {
      const active = this.importantBtn?.classList.contains('active') ?? false;
      this.callbacks.onFilterChange({ important_only: !active }, true);
    });

    this.trashBtn?.addEventListener('click', () => {
      const active = this.trashBtn?.classList.contains('active-danger') ?? false;
      this.callbacks.onFilterChange({ deleted_only: !active }, true);
    });

    this.corpusEl?.addEventListener('click', (e) => {
      const target = e.target as HTMLElement | null;
      const projBtn = target?.closest<HTMLButtonElement>('[data-kpi-project]');
      if (projBtn) {
        const proj = projBtn.dataset.kpiProject || '';
        const next = this.currentProject === proj ? '' : proj;
        this.callbacks.onFilterChange({ project: next }, true);
      }
    });

    this.recalledEl?.addEventListener('click', (e) => {
      const target = e.target as HTMLElement | null;
      const memBtn = target?.closest<HTMLButtonElement>('[data-kpi-memory]');
      if (memBtn) {
        const id = Number(memBtn.dataset.kpiMemory);
        if (Number.isFinite(id)) this.callbacks.onOpenMemoryDetail(id);
      }
    });

    this.opsCellEl?.addEventListener('click', (e) => {
      const target = e.target as HTMLElement | null;
      if (target?.closest('[data-ops-trigger]')) {
        this.callbacks.onTriggerConsolidate();
        return;
      }
      const relBtn = target?.closest<HTMLButtonElement>('[data-ops-release]');
      if (relBtn?.dataset.opsRelease) {
        this.callbacks.onReleaseLease(relBtn.dataset.opsRelease);
        return;
      }
      if (target?.closest('[data-ops-failed-toggle]')) {
        this.failedDrawerOpen = !this.failedDrawerOpen;
        if (this.lastVm) this.renderOpsCell(this.lastVm, true);
        return;
      }
      if (target?.closest('[data-ops-lastrun-toggle]')) {
        this.lastRunErrorOpen = !this.lastRunErrorOpen;
        if (this.lastVm) this.renderOpsCell(this.lastVm, true);
      }
    });

    this.bulkEl?.addEventListener('click', (e) => {
      const target = e.target as HTMLElement | null;
      if (target?.closest('[data-bulk-clear]')) {
        this.callbacks.onClearSelection();
        return;
      }
      const ids = Array.from(this.currentSelectedIds);
      if (ids.length === 0) return;
      if (target?.closest('[data-bulk-pin]')) {
        this.callbacks.onBatchPin(ids, true);
      } else if (target?.closest('[data-bulk-unpin]')) {
        this.callbacks.onBatchPin(ids, false);
      } else if (target?.closest('[data-bulk-restore]')) {
        this.callbacks.onRestore(ids);
      } else if (target?.closest('[data-bulk-soft-delete]')) {
        this.callbacks.onSoftDelete(this.resolveSelectedItems(ids, null));
      } else if (target?.closest('[data-bulk-hard-delete]')) {
        this.callbacks.onHardDelete(this.resolveSelectedItems(ids, 'deleted'));
      }
    });

    this.tableEl?.addEventListener('change', (e) => {
      const target = e.target as HTMLInputElement | null;
      if (!target) return;
      if (target.matches('[data-check-all]')) {
        this.callbacks.onToggleSelectAll(this.currentPageIds, target.checked);
      } else if (target.matches('[data-row-check]')) {
        this.callbacks.onToggleSelect(Number(target.dataset.rowCheck), target.checked);
      }
    });

    this.tableEl?.addEventListener('click', (e) => {
      const target = e.target as HTMLElement | null;
      if (!target) return;
      if (target.closest('[data-row-check], [data-check-all]')) {
        return;
      }
      const pinBtn = target.closest<HTMLButtonElement>('[data-row-pin]');
      if (pinBtn) {
        const item = this.currentItemById.get(Number(pinBtn.dataset.rowPin));
        if (item) this.callbacks.onTogglePin(item);
        return;
      }
      const softBtn = target.closest<HTMLButtonElement>('[data-row-soft-delete]');
      if (softBtn) {
        const item = this.currentItemById.get(Number(softBtn.dataset.rowSoftDelete));
        if (item) this.callbacks.onSoftDelete([item]);
        return;
      }
      const restoreBtn = target.closest<HTMLButtonElement>('[data-row-restore]');
      if (restoreBtn) {
        this.callbacks.onRestore([Number(restoreBtn.dataset.rowRestore)]);
        return;
      }
      const hardBtn = target.closest<HTMLButtonElement>('[data-row-hard-delete]');
      if (hardBtn) {
        const item = this.currentItemById.get(Number(hardBtn.dataset.rowHardDelete));
        if (item) this.callbacks.onHardDelete([item]);
        return;
      }
      if (target.closest('[data-page-prev]')) {
        if (this.currentHasPrev) {
          this.callbacks.onPageChange(Math.max(0, this.currentOffset - this.currentLimit));
        }
        return;
      }
      if (target.closest('[data-page-next]')) {
        if (this.currentHasNext) {
          this.callbacks.onPageChange(this.currentOffset + this.currentLimit);
        }
        return;
      }
      const row = target.closest<HTMLTableRowElement>('tr[data-row-id]');
      if (row) {
        this.callbacks.onOpenMemoryDetail(Number(row.dataset.rowId));
      }
    });

    this.update(vm);
  }

  private resolveSelectedItems(ids: number[], deletedAt: string | null): MemoryListItem[] {
    const selectedItems = this.currentItems.filter((it) => this.currentSelectedIds.has(it.id));
    if (selectedItems.length === ids.length) return selectedItems;
    return ids.map(
      (id) =>
        this.currentItemById.get(id) ?? {
          id,
          title: `#${id}`,
          preview: '',
          mem_type: '',
          project: '',
          scope: '',
          topic_key: null,
          pinned: false,
          created_at: '',
          updated_at: '',
          deleted_at: deletedAt,
          revision_count: 1,
          usage_count: 0,
          last_usage: null,
          is_important: false,
        },
    );
  }

  update(vm: OverviewViewModel): void {
    if (!this.container) return;
    this.lastVm = vm;
    this.currentItems = vm.list?.items ?? [];
    this.currentItemById = new Map(this.currentItems.map((it) => [it.id, it]));
    this.currentSelectedIds = vm.selectedIds;
    this.currentProject = vm.filter.project.trim();
    this.renderCorpusAndBudget(vm);
    this.renderOpsCell(vm, false);
    this.syncToolbar(vm);
    this.renderBulkBar(vm);
    this.renderTable(vm);
  }

  private renderCorpusAndBudget(vm: OverviewViewModel): void {
    if (!this.corpusEl || !this.budgetEl || !this.recalledEl) return;
    const ov = vm.overview;
    const key = `${ov ? `${ov.active_memories}|${ov.deleted_memories}|${ov.important_memories}|${ov.total_exact_recalls}|${ov.total_search_hits}|${ov.projects.length}|${ov.summaries.length}|${ov.top_recalled.length}` : 'null'}|${vm.filter.project}`;
    if (key === this.lastCorpusKey) return;
    this.lastCorpusKey = key;

    if (!ov) {
      this.corpusEl.innerHTML = `
        <div class="telemetry-head"><span class="telemetry-title">有效记忆</span></div>
        <div class="telemetry-figure">—</div>
        <div class="muted">正在加载索引…</div>
      `;
      this.budgetEl.innerHTML = `
        <div class="telemetry-head"><span class="telemetry-title">开场摘要预算</span></div>
        <div class="muted">正在读取 memory_summary.md…</div>
      `;
      this.recalledEl.innerHTML = '';
      return;
    }

    const topProjects = [...ov.projects]
      .sort((a, b) => b.active_count - a.active_count)
      .slice(0, 5);

    this.corpusEl.innerHTML = `
      <div class="telemetry-head">
        <span class="telemetry-title">有效记忆</span>
        <span class="tag tag-accent">精确召回 ${formatNumber(ov.total_exact_recalls)}</span>
      </div>
      <div class="telemetry-figure-row">
        <span class="telemetry-figure">${formatNumber(ov.active_memories)}</span>
        <div class="telemetry-meta-list">
          <span class="telemetry-meta-item">重要 <strong>${formatNumber(ov.important_memories)}</strong></span>
          <span class="telemetry-meta-item">回收站 <strong>${formatNumber(ov.deleted_memories)}</strong></span>
        </div>
      </div>
      <div class="project-index">
        ${
          topProjects.length > 0
            ? topProjects
                .map(
                  (p) =>
                    `<button type="button" class="index-tab ${
                      vm.filter.project === p.name ? 'active' : ''
                    }" data-kpi-project="${escapeHtml(p.name)}" title="筛选项目 ${escapeHtml(
                      p.name,
                    )}（${p.active_count} 条）"><span class="index-tab-name">${escapeHtml(
                      p.name,
                    )}</span><span class="index-tab-count">${formatNumber(p.active_count)}</span></button>`,
                )
                .join('')
            : `<span class="muted">暂无项目分布</span>`
        }
      </div>
    `;

    const summaryBars = pickSummaryBars(ov.summaries);
    this.budgetEl.innerHTML = `
      <div class="telemetry-head">
        <span class="telemetry-title">开场摘要预算</span>
        <span class="mono muted">memory_summary.md</span>
      </div>
      ${
        summaryBars.length > 0
          ? `<div class="meter-stack">
              ${summaryBars
                .map((s) => {
                  const bytesOver = s.exists && s.bytes !== undefined && s.bytes >= 10_000;
                  const isOver = s.over_budget || bytesOver;
                  const ratio = pct(s.est_tokens, s.max_tokens);
                  const tone = budgetTone(s.est_tokens, s.max_tokens, isOver);
                  const bytesText = s.bytes !== undefined ? formatBytes(s.bytes) : '';
                  const healthTag = !s.exists
                    ? '<span class="tag tag-neutral">未建</span>'
                    : isOver
                      ? '<span class="tag tag-crimson">超限</span>'
                      : !s.valid_v1
                        ? '<span class="tag tag-brass" title="不符合 v1 四标题结构">格式异常</span>'
                        : '<span class="tag tag-jade">v1</span>';
                  return `
                    <div class="meter-item" title="${escapeHtml(s.label)}：${s.chars}/${s.max_chars} 字符，${
                      s.est_tokens
                    }/${s.max_tokens} tokens${bytesText ? `，${bytesText}` : ''}，开场注入 ${s.injection_count} 次">
                      <div class="meter-row">
                        <span class="meter-name">
                          <span class="meter-name-text">${escapeHtml(s.label)}</span>
                          ${healthTag}
                        </span>
                        <span class="meter-stats">
                          <span>${formatNumber(s.est_tokens)} / ${formatNumber(s.max_tokens)} t</span>
                          <span>注入 ${formatNumber(s.injection_count)}</span>
                        </span>
                      </div>
                      <div class="meter-track">
                        <div class="meter-fill ${tone}" style="width: ${ratio}%"></div>
                      </div>
                    </div>
                  `;
                })
                .join('')}
            </div>`
          : `<div class="muted">尚未生成开场摘要，首次整理后自动建立。</div>`
      }
    `;

    const topRecalled = ov.top_recalled.slice(0, 3);
    if (topRecalled.length > 0) {
      this.recalledEl.innerHTML = `
        <div class="recalled-ribbon">
          <span class="recalled-label">高频召回（搜索热度 ${formatNumber(ov.total_search_hits)}）</span>
          <div class="recalled-list">
            ${topRecalled
              .map(
                (r) =>
                  `<button type="button" class="recalled-item" data-kpi-memory="${r.id}" title="${escapeHtml(
                    r.title,
                  )}（精确召回 ${r.usage_count} 次）">${
                    r.pinned ? `<span class="text-brass inline-icon">${ICONS.pinFilled}</span>` : ''
                  }<span class="recalled-item-title">${escapeHtml(
                    r.title,
                  )}</span><span class="recalled-item-hits">${formatNumber(r.usage_count)}</span></button>`,
              )
              .join('')}
          </div>
        </div>
      `;
    } else {
      this.recalledEl.innerHTML = '';
    }
  }

  private renderOpsCell(vm: OverviewViewModel, force: boolean): void {
    if (!this.opsCellEl || !this.opsPanelsEl) return;
    const ov = vm.overview;
    const ops = vm.ops;
    const key = [
      ov?.backlog_sessions ?? '',
      ov?.auto_consolidate_enabled ?? '',
      ov?.auto_model ?? '',
      ov?.last_consolidation?.finished_at ?? '',
      ov?.last_consolidation?.sessions_processed ?? '',
      ops?.backlog_global ?? '',
      ops?.phase1_backend ?? '',
      ops?.phase2_model ?? '',
      ops?.active_lease?.run_id ?? '',
      ops?.active_lease?.status ?? '',
      ops?.last_run?.run_id ?? '',
      ops?.last_run?.status ?? '',
      ops?.failed_sessions.length ?? 0,
      vm.triggeringConsolidate ? 1 : 0,
      vm.awaitingLeaseStart ? 1 : 0,
      vm.releasingLease ? 1 : 0,
      this.failedDrawerOpen ? 1 : 0,
      this.lastRunErrorOpen ? 1 : 0,
    ].join('|');
    if (!force && key === this.lastOpsKey) return;
    this.lastOpsKey = key;

    if (!ov && !ops) {
      this.opsCellEl.innerHTML = `
        <div class="telemetry-head"><span class="telemetry-title">后台整理</span></div>
        <div class="telemetry-figure">—</div>
        <div class="muted">正在检测状态…</div>
      `;
      this.opsPanelsEl.innerHTML = '';
      return;
    }

    const isGateway = ops?.phase1_backend === 'gateway';
    const lease = ops?.active_lease ?? null;
    const failed = ops?.failed_sessions ?? [];
    const lastRun = ops?.last_run ?? null;
    const showLastRunFailure = !lease && !vm.awaitingLeaseStart && lastRun?.status === 'failed';
    const lastRunTs = lastRun?.finished_at || lastRun?.started_at || '';
    const backlogCount = ops ? ops.backlog_global : (ov?.backlog_sessions ?? 0);

    const triggerDisabled = !ops || !isGateway || Boolean(lease) || vm.triggeringConsolidate || vm.awaitingLeaseStart;
    const triggerTitle = !ops
      ? '正在同步状态'
      : !isGateway
        ? 'native 模式请在聊天中输入 /consolidate-memory'
        : lease || vm.awaitingLeaseStart
          ? '已有运行中的整理任务'
          : '在后台运行 agy-memory consolidate auto';

    const statusBadge = lease
      ? `<span class="tag tag-accent">整理中</span>`
      : vm.awaitingLeaseStart
        ? `<span class="tag tag-accent">启动中</span>`
        : ov?.auto_consolidate_enabled
          ? `<span class="tag tag-jade">自动已开</span>`
          : `<span class="tag tag-neutral">自动已停</span>`;

    const backendDisplay = ops
      ? isGateway
        ? `网关无头 / ${ops.phase2_model || '默认模型'}`
        : `原生代理 / ${ov?.auto_model || '默认模型'}`
      : ov?.auto_model || '—';

    const lastCons = ov?.last_consolidation;
    const lastConsSummary = lastCons?.finished_at
      ? `${formatRelativeTime(lastCons.finished_at)}（处理 ${formatNumber(lastCons.sessions_processed)} 条）`
      : '尚无完成记录';

    this.opsCellEl.innerHTML = `
      <div class="telemetry-head">
        <span class="telemetry-title">后台整理</span>
        ${statusBadge}
      </div>
      <div class="ops-primary-row">
        <div class="telemetry-figure-row">
          <span class="telemetry-figure">${formatNumber(backlogCount)}</span>
          <span class="muted">待整理会话</span>
        </div>
        <button
          type="button"
          class="btn btn-sm ${isGateway && !lease && !vm.awaitingLeaseStart ? 'btn-primary' : ''}"
          data-ops-trigger
          ${triggerDisabled ? 'disabled' : ''}
          title="${escapeHtml(triggerTitle)}"
        >
          ${vm.triggeringConsolidate || vm.awaitingLeaseStart ? '启动中…' : '立即整理'}
        </button>
      </div>
      <div class="ops-meta-grid">
        <div class="ops-meta-line">
          <span class="muted">引擎</span>
          <span class="ops-meta-val mono" title="${escapeHtml(backendDisplay)}">${escapeHtml(backendDisplay)}</span>
        </div>
        <div class="ops-meta-line">
          <span class="muted">上次完成</span>
          <span class="ops-meta-val" title="${escapeHtml(lastCons?.finished_at || '')}">${escapeHtml(lastConsSummary)}</span>
        </div>
      </div>
      ${
        lease || showLastRunFailure || failed.length > 0
          ? `<div class="ops-actions-strip">
              ${
                lease
                  ? `<span class="tag tag-accent mono" title="开始：${escapeHtml(formatLocalTime(lease.started_at))}，到期：${escapeHtml(
                      formatLocalTime(lease.lease_expires_at),
                    )}">${escapeHtml(lease.run_id)}</span>
                     <button type="button" class="btn btn-sm btn-warning" data-ops-release="${escapeHtml(
                       lease.run_id,
                     )}" ${vm.releasingLease ? 'disabled' : ''}>${vm.releasingLease ? '释放中…' : '释放租约'}</button>`
                  : ''
              }
              ${
                showLastRunFailure
                  ? `<button type="button" class="btn btn-sm btn-danger" data-ops-lastrun-toggle title="${escapeHtml(
                      lastRun?.error_message || '',
                    )}">最近失败（${escapeHtml(formatRelativeTime(lastRunTs))}）${this.lastRunErrorOpen ? '▴' : '▾'}</button>`
                  : ''
              }
              ${
                failed.length > 0
                  ? `<button type="button" class="btn btn-sm btn-danger" data-ops-failed-toggle>失败会话 ${failed.length} ${
                      this.failedDrawerOpen ? '▴' : '▾'
                    }</button>`
                  : ''
              }
            </div>`
          : ''
      }
    `;

    const diagBlocks: string[] = [];
    if (showLastRunFailure && this.lastRunErrorOpen && lastRun) {
      diagBlocks.push(`
        <div class="ops-failed-panel">
          <div class="ops-failed-row">
            <span><strong>最近整理失败</strong> <span class="mono">${escapeHtml(lastRun.run_id)}</span> (${escapeHtml(
              lastRun.repo_id || 'global',
            )})</span>
            <span class="muted num">${escapeHtml(formatLocalTime(lastRunTs))}，耗时 ${escapeHtml(
              formatDurationMs(lastRun.duration_ms),
            )}</span>
          </div>
          <pre class="ops-error-pre">${escapeHtml(lastRun.error_message || '未知错误')}</pre>
        </div>
      `);
    }
    if (failed.length > 0 && this.failedDrawerOpen) {
      diagBlocks.push(`
        <div class="ops-failed-panel">
          ${failed
            .map(
              (f) => `<div class="ops-failed-row">
                <span><span class="mono">${escapeHtml(f.conversation_id)}</span> (${escapeHtml(
                  f.repo_id || 'global',
                )})，失败 ${f.fail_count} 次</span>
                <span class="muted" title="${escapeHtml(f.last_error || '')}">${escapeHtml(
                  (f.last_error || '').slice(0, 120),
                )}</span>
              </div>`,
            )
            .join('')}
        </div>
      `);
    }
    this.opsPanelsEl.innerHTML =
      diagBlocks.length > 0 ? `<div class="ops-diagnostics">${diagBlocks.join('')}</div>` : '';
  }

  private syncToolbar(vm: OverviewViewModel): void {
    const ov = vm.overview;
    if (this.searchInput && document.activeElement !== this.searchInput) {
      this.searchInput.value = vm.filter.query;
    }
    if (this.clearSearchBtn) {
      this.clearSearchBtn.style.display = vm.filter.query ? 'inline-flex' : 'none';
    }

    if (this.projectSelect) {
      const projects = ov?.projects ?? [];
      const optionsHtml = [
        `<option value="">全部项目${ov ? ` (${projects.length})` : ''}</option>`,
        ...projects.map(
          (p) =>
            `<option value="${escapeHtml(p.name)}">${escapeHtml(p.name)} (${formatNumber(p.active_count)})</option>`,
        ),
      ].join('');
      if (this.projectSelect.innerHTML !== optionsHtml) {
        this.projectSelect.innerHTML = optionsHtml;
      }
      this.projectSelect.value = vm.filter.project;
    }

    const selectedProject = vm.filter.project.trim();
    this.currentProject = selectedProject;
    if (this.clearProjectBtn) {
      const hasProject = selectedProject !== '';
      this.clearProjectBtn.style.display = hasProject ? 'inline-flex' : 'none';
      this.clearProjectBtn.disabled = !hasProject;
      if (hasProject) {
        const isGlobal = selectedProject === 'global';
        this.clearProjectBtn.innerHTML = `${ICONS.trash}${isGlobal ? '重置全局记忆' : '清除该项目记忆'}`;
        this.clearProjectBtn.title = isGlobal
          ? '重置 global 全局记忆'
          : `清除项目 ${selectedProject} 的全部记忆`;
      }
    }

    if (this.typeSelect) {
      const types = ov?.types ?? [];
      const optionsHtml = [
        `<option value="">全部类型</option>`,
        ...types.map(
          (t) => `<option value="${escapeHtml(t.name)}">${escapeHtml(typeLabel(t.name))} (${formatNumber(t.count)})</option>`,
        ),
      ].join('');
      if (this.typeSelect.innerHTML !== optionsHtml) {
        this.typeSelect.innerHTML = optionsHtml;
      }
      this.typeSelect.value = vm.filter.mem_type;
    }

    if (this.sortSelect) {
      this.sortSelect.value = vm.filter.sort_by;
    }

    if (this.importantBtn) {
      this.importantBtn.classList.toggle('active', vm.filter.important_only);
    }

    if (this.trashBtn) {
      this.trashBtn.classList.toggle('active-danger', vm.filter.deleted_only);
    }
    if (this.toolbarMetaEl) {
      this.toolbarMetaEl.textContent = `回收站 (${formatNumber(ov?.deleted_memories ?? 0)})`;
    }
  }

  private renderBulkBar(vm: OverviewViewModel): void {
    if (!this.bulkEl) return;
    const count = vm.selectedIds.size;
    if (count === 0) {
      this.bulkEl.innerHTML = '';
      return;
    }

    this.bulkEl.innerHTML = `
      <div class="bulk-bar">
        <div class="bulk-info">
          <span>已选择 ${count} 条记忆</span>
          <button type="button" class="btn btn-sm btn-ghost" data-bulk-clear>取消选择</button>
        </div>
        <div class="bulk-actions">
          ${
            vm.filter.deleted_only
              ? `
                <button type="button" class="btn btn-sm btn-primary" data-bulk-restore>${ICONS.restore}恢复</button>
                <button type="button" class="btn btn-sm btn-danger" data-bulk-hard-delete>${ICONS.trash}永久清空</button>
              `
              : `
                <button type="button" class="btn btn-sm" data-bulk-pin>${ICONS.pinFilled}置顶</button>
                <button type="button" class="btn btn-sm" data-bulk-unpin>${ICONS.pin}取消置顶</button>
                <button type="button" class="btn btn-sm btn-danger" data-bulk-soft-delete>${ICONS.trash}移入回收站</button>
              `
          }
        </div>
      </div>
    `;
  }

  private renderTable(vm: OverviewViewModel): void {
    if (!this.tableEl) return;

    if (vm.listError) {
      this.tableEl.innerHTML = `
        <div class="empty-state">
          <div class="banner banner-danger">${ICONS.warning}<span>${escapeHtml(vm.listError)}</span></div>
        </div>
      `;
      return;
    }

    if (vm.listLoading && !vm.list) {
      this.tableEl.innerHTML = `
        <div class="empty-state">
          <div class="empty-title">正在读取记忆账本…</div>
        </div>
      `;
      return;
    }

    const items = vm.list?.items ?? [];
    const total = vm.list?.total ?? 0;
    const limit = vm.list?.limit ?? vm.filter.limit;
    const offset = vm.list?.offset ?? vm.filter.offset;

    if (items.length === 0) {
      this.tableEl.innerHTML = `
        <div class="empty-state">
          <div class="empty-title">${vm.filter.deleted_only ? '回收站中没有记忆' : '没有匹配的记忆条目'}</div>
          <div>${
            vm.filter.deleted_only
              ? '移入回收站的记忆会保留在这里，可随时恢复或永久清空。'
              : '调整搜索关键词、项目或筛选条件后再试。'
          }</div>
        </div>
      `;
      return;
    }

    const pageIds = items.map((it) => it.id);
    this.currentPageIds = pageIds;
    const allChecked = pageIds.length > 0 && pageIds.every((id) => vm.selectedIds.has(id));
    const someChecked = !allChecked && pageIds.some((id) => vm.selectedIds.has(id));

    const rowsHtml = items
      .map((item) => {
        const checked = vm.selectedIds.has(item.id);
        const subtitle = item.topic_key || item.preview || '';
        const timeTooltip = `存入：${item.created_at}\n更新：${item.updated_at}${
          item.deleted_at ? `\n删除：${item.deleted_at}` : ''
        }`;
        return `
          <tr class="clickable-row ${checked ? 'selected-row' : ''}" data-row-id="${item.id}">
            <td class="col-check">
              <input type="checkbox" data-row-check="${item.id}" ${checked ? 'checked' : ''} aria-label="选择记忆 #${
                item.id
              }" />
            </td>
            <td class="col-pin">
              <button
                type="button"
                class="pin-btn ${item.pinned ? 'pinned' : ''}"
                data-row-pin="${item.id}"
                title="${item.pinned ? '取消置顶' : '置顶记忆'}"
                aria-label="${item.pinned ? '取消置顶' : '置顶记忆'}"
              >${item.pinned ? ICONS.pinFilled : ICONS.pin}</button>
            </td>
            <td>
              <div class="cell-title-wrap">
                <div class="cell-title-line">
                  <span class="cell-title" title="${escapeHtml(item.title)}">${escapeHtml(
                    item.title || `记忆 #${item.id}`,
                  )}</span>
                  ${item.is_important ? `<span class="tag tag-brass">重要</span>` : ''}
                </div>
                ${
                  subtitle
                    ? `<div class="cell-sub ${item.topic_key ? 'mono' : ''}" title="${escapeHtml(
                        subtitle,
                      )}">${escapeHtml(subtitle)}</div>`
                    : ''
                }
              </div>
            </td>
            <td>
              <div class="cell-tags">
                <span class="tag tag-neutral">${escapeHtml(item.project || 'global')}</span>
                <span class="tag ${typeToneClass(item.mem_type)}">${escapeHtml(typeLabel(item.mem_type))}</span>
              </div>
            </td>
            <td class="cell-time col-num" title="${escapeHtml(timeTooltip)}">
              ${escapeHtml(formatLocalTime(item.created_at))}
              ${
                item.revision_count > 1
                  ? `<span class="cell-time-sub">第 ${item.revision_count} 版（${escapeHtml(
                      formatRelativeTime(item.updated_at),
                    )}）</span>`
                  : ''
              }
            </td>
            <td class="col-num">
              <div class="usage-cell" title="${escapeHtml(
                item.last_usage ? `最近召回：${item.last_usage}` : '尚未精确召回',
              )}">
                <span class="usage-count ${item.usage_count > 0 ? 'hot' : ''}">${formatNumber(item.usage_count)}</span>
                <span class="usage-recency">${escapeHtml(formatRelativeTime(item.last_usage))}</span>
              </div>
            </td>
            <td class="col-actions">
              <div class="row-actions">
                ${
                  vm.filter.deleted_only
                    ? `
                      <button type="button" class="btn btn-sm" data-row-restore="${item.id}">${ICONS.restore}恢复</button>
                      <button type="button" class="btn btn-sm btn-danger" data-row-hard-delete="${item.id}">${ICONS.trash}清空</button>
                    `
                    : `
                      <button type="button" class="btn btn-sm btn-ghost" data-row-soft-delete="${item.id}" title="移入回收站">${ICONS.trash}删除</button>
                    `
                }
              </div>
            </td>
          </tr>
        `;
      })
      .join('');

    const start = total === 0 ? 0 : offset + 1;
    const end = Math.min(offset + items.length, total);
    const currentPage = Math.floor(offset / Math.max(1, limit)) + 1;
    const totalPages = Math.max(1, Math.ceil(total / Math.max(1, limit)));
    const hasPrev = offset > 0;
    const hasNext = offset + limit < total;
    this.currentHasPrev = hasPrev;
    this.currentHasNext = hasNext;
    this.currentOffset = offset;
    this.currentLimit = limit;

    this.tableEl.innerHTML = `
      <div class="table-scroll ${vm.listLoading ? 'is-loading' : ''}">
        <table class="data-table">
          <thead>
            <tr>
              <th class="col-check">
                <input type="checkbox" data-check-all ${allChecked ? 'checked' : ''} aria-label="全选本页" />
              </th>
              <th class="col-pin" title="置顶">置顶</th>
              <th>标题与主题</th>
              <th>项目与类型</th>
              <th class="col-num">存入时间</th>
              <th class="col-num">精确召回</th>
              <th class="col-actions">操作</th>
            </tr>
          </thead>
          <tbody>${rowsHtml}</tbody>
        </table>
      </div>
      <div class="pagination">
        <span>显示第 ${formatNumber(start)}–${formatNumber(end)} 条，共 ${formatNumber(total)} 条</span>
        <div class="pagination-controls">
          <button type="button" class="btn btn-sm" data-page-prev ${hasPrev ? '' : 'disabled'}>上一页</button>
          <span class="muted">${currentPage} / ${totalPages}</span>
          <button type="button" class="btn btn-sm" data-page-next ${hasNext ? '' : 'disabled'}>下一页</button>
        </div>
      </div>
    `;

    const checkAll = this.tableEl.querySelector<HTMLInputElement>('[data-check-all]');
    if (checkAll) {
      checkAll.indeterminate = someChecked;
    }
  }
}
