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

export class OverviewTabView {
  private container: HTMLElement | null = null;
  private kpiEl: HTMLElement | null = null;
  private opsEl: HTMLElement | null = null;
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
  private lastKpiOverview: OverviewData | null | undefined = undefined;
  private lastKpiProject = '';
  private lastKpiModeKey = '';
  private failedDrawerOpen = false;
  private lastRunErrorOpen = false;
  private lastOpsVm: {
    ops: OpsStatus | null;
    trig: boolean;
    awaiting: boolean;
    rel: boolean;
    open: boolean;
    errOpen: boolean;
  } | null = null;

  constructor(callbacks: OverviewTabCallbacks) {
    this.callbacks = callbacks;
  }

  mount(container: HTMLElement, vm: OverviewViewModel): void {
    this.container = container;
    this.lastKpiOverview = undefined;
    this.lastKpiProject = '';
    this.lastKpiModeKey = '';
    this.lastOpsVm = null;
    this.container.innerHTML = `
      <div data-ov-kpi></div>
      <div data-ov-ops></div>
      <div class="toolbar" data-ov-toolbar>
        <div class="search-box">
          <span class="search-icon">${ICONS.search}</span>
          <input
            type="text"
            class="search-input"
            data-ov-search
            placeholder="搜索标题、正文、主题键…"
            autocomplete="off"
          />
          <button type="button" class="search-clear" data-ov-search-clear aria-label="清空搜索" style="display:none;">×</button>
        </div>
        <select class="select-input" data-ov-project aria-label="按项目筛选"></select>
        <button type="button" class="btn btn-danger" data-ov-clear-project style="display:none;" disabled>${ICONS.trash}清除该项目记忆</button>
        <select class="select-input" data-ov-type aria-label="按类型筛选"></select>
        <button type="button" class="pill-toggle" data-ov-important>${ICONS.star}<span>仅看重要</span></button>
        <button type="button" class="pill-toggle" data-ov-trash>${ICONS.trash}<span data-ov-trash-label>回收站 (0)</span></button>
        <span class="toolbar-spacer"></span>
        <select class="select-input" data-ov-sort aria-label="排序方式">
          <option value="usage">召回最多</option>
          <option value="created">最新存入</option>
          <option value="updated">最近更新</option>
        </select>
      </div>
      <div data-ov-bulk></div>
      <div class="panel" data-ov-table></div>
    `;

    this.kpiEl = this.container.querySelector('[data-ov-kpi]');
    this.opsEl = this.container.querySelector('[data-ov-ops]');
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

    this.opsEl?.addEventListener('click', (e) => {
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
        this.renderOps(
          this.lastOpsVm
            ? ({
                ops: this.lastOpsVm.ops,
                triggeringConsolidate: this.lastOpsVm.trig,
                awaitingLeaseStart: this.lastOpsVm.awaiting,
                releasingLease: this.lastOpsVm.rel,
              } as OverviewViewModel)
            : null,
        );
        return;
      }
      if (target?.closest('[data-ops-lastrun-toggle]')) {
        this.lastRunErrorOpen = !this.lastRunErrorOpen;
        this.renderOps(
          this.lastOpsVm
            ? ({
                ops: this.lastOpsVm.ops,
                triggeringConsolidate: this.lastOpsVm.trig,
                awaitingLeaseStart: this.lastOpsVm.awaiting,
                releasingLease: this.lastOpsVm.rel,
              } as OverviewViewModel)
            : null,
        );
      }
    });

    // Event delegation avoids allocating ~150 per-row listeners on every render.
    this.kpiEl?.addEventListener('click', (e) => {
      const target = e.target as HTMLElement | null;
      const projBtn = target?.closest<HTMLButtonElement>('[data-kpi-project]');
      if (projBtn) {
        const proj = projBtn.dataset.kpiProject || '';
        const next = this.lastKpiProject === proj ? '' : proj;
        this.callbacks.onFilterChange({ project: next }, true);
        return;
      }
      const memBtn = target?.closest<HTMLButtonElement>('[data-kpi-memory]');
      if (memBtn) {
        const id = Number(memBtn.dataset.kpiMemory);
        if (Number.isFinite(id)) this.callbacks.onOpenMemoryDetail(id);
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
    this.currentItems = vm.list?.items ?? [];
    this.currentItemById = new Map(this.currentItems.map((it) => [it.id, it]));
    this.currentSelectedIds = vm.selectedIds;
    this.renderKpis(vm);
    this.renderOps(vm);
    this.syncToolbar(vm);
    this.renderBulkBar(vm);
    this.renderTable(vm);
  }

  private renderOps(vm: OverviewViewModel | null): void {
    if (!this.opsEl || !vm) return;
    const ops = vm.ops;
    const trig = vm.triggeringConsolidate;
    const awaiting = vm.awaitingLeaseStart;
    const rel = vm.releasingLease;
    if (
      this.lastOpsVm &&
      this.lastOpsVm.ops === ops &&
      this.lastOpsVm.trig === trig &&
      this.lastOpsVm.awaiting === awaiting &&
      this.lastOpsVm.rel === rel &&
      this.lastOpsVm.open === this.failedDrawerOpen &&
      this.lastOpsVm.errOpen === this.lastRunErrorOpen
    ) {
      return;
    }
    this.lastOpsVm = {
      ops,
      trig,
      awaiting,
      rel,
      open: this.failedDrawerOpen,
      errOpen: this.lastRunErrorOpen,
    };
    if (!ops) {
      this.opsEl.innerHTML = '';
      return;
    }
    const isGateway = ops.phase1_backend === 'gateway';
    const lease = ops.active_lease;
    const failed = ops.failed_sessions;
    const lastRun = ops.last_run ?? null;
    const showLastRunFailure = !lease && !awaiting && lastRun?.status === 'failed';
    const lastRunTs = lastRun?.finished_at || lastRun?.started_at || '';
    const lastRunDuration =
      lastRun?.duration_ms !== null && lastRun?.duration_ms !== undefined && lastRun.duration_ms >= 0
        ? lastRun.duration_ms >= 1000
          ? `${(lastRun.duration_ms / 1000).toFixed(1)}s`
          : `${lastRun.duration_ms}ms`
        : '—';
    const triggerDisabled = !isGateway || Boolean(lease) || trig || awaiting;
    const triggerTitle = !isGateway
      ? 'native 模式请在聊天中使用 /consolidate-memory'
      : lease || awaiting
        ? '当前已有运行中的整理任务'
        : '在后台启动 agy-memory consolidate auto';

    this.opsEl.innerHTML = `
      <div class="ops-bar">
        <span class="badge ${ops.backlog_global > 0 ? 'badge-warning' : 'badge-neutral'}">全局积压 ${formatNumber(ops.backlog_global)}</span>
        <span class="badge badge-neutral mono">${escapeHtml(ops.phase1_backend)} · P2: ${escapeHtml(ops.phase2_model || '—')}</span>
        ${
          lease
            ? `<span class="badge badge-info mono" title="开始: ${escapeHtml(formatLocalTime(lease.started_at))} · 到期: ${escapeHtml(formatLocalTime(lease.lease_expires_at))}">整理中 · ${escapeHtml(lease.run_id)} (${escapeHtml(lease.status)})</span>
               <button type="button" class="btn btn-sm btn-warning" data-ops-release="${escapeHtml(lease.run_id)}" ${rel ? 'disabled' : ''}>${rel ? '释放中…' : '释放租约'}</button>`
            : awaiting
              ? `<span class="badge badge-info">后台整理启动中…</span>`
              : `<span class="badge badge-success">无活动租约</span>`
        }
        ${
          showLastRunFailure
            ? `<button type="button" class="btn btn-sm btn-danger" data-ops-lastrun-toggle title="${escapeHtml(lastRun?.error_message || '')}">最近整理失败 (${escapeHtml(formatRelativeTime(lastRunTs))}) ${this.lastRunErrorOpen ? '▴' : '▾'}</button>`
            : ''
        }
        ${
          failed.length > 0
            ? `<button type="button" class="btn btn-sm btn-danger" data-ops-failed-toggle>失败会话 (${failed.length}) ${this.failedDrawerOpen ? '▴' : '▾'}</button>`
            : ''
        }
        <span class="toolbar-spacer"></span>
        <button type="button" class="btn btn-sm ${isGateway && !lease && !awaiting ? 'btn-primary' : ''}" data-ops-trigger ${triggerDisabled ? 'disabled' : ''} title="${escapeHtml(triggerTitle)}">
          ${trig || awaiting ? '启动中…' : '立即整理'}
        </button>
      </div>
      ${
        showLastRunFailure && this.lastRunErrorOpen && lastRun
          ? `<div class="ops-failed-panel">
              <div class="ops-failed-row">
                <span><strong>最近整理失败</strong> · <span class="mono">${escapeHtml(lastRun.run_id)}</span> · ${escapeHtml(lastRun.repo_id || 'global')}</span>
                <span class="muted">${escapeHtml(formatLocalTime(lastRunTs))} · 耗时 ${escapeHtml(lastRunDuration)}</span>
              </div>
              <pre class="ops-error-pre">${escapeHtml(lastRun.error_message || '未知错误')}</pre>
            </div>`
          : ''
      }
      ${
        failed.length > 0 && this.failedDrawerOpen
          ? `<div class="ops-failed-panel">
              ${failed
                .map(
                  (f) => `<div class="ops-failed-row">
                    <span><span class="mono">${escapeHtml(f.conversation_id)}</span> · ${escapeHtml(f.repo_id || 'global')} · 失败 ${f.fail_count} 次</span>
                    <span class="muted" title="${escapeHtml(f.last_error || '')}">${escapeHtml((f.last_error || '').slice(0, 120))}</span>
                  </div>`,
                )
                .join('')}
            </div>`
          : ''
      }
    `;
  }

  private renderKpis(vm: OverviewViewModel): void {
    if (!this.kpiEl) return;
    const modeKey = `${vm.ops?.phase1_backend ?? ''}|${vm.ops?.phase2_model ?? ''}|${vm.ops?.active_lease?.run_id ?? ''}|${vm.ops?.active_lease?.status ?? ''}|${vm.awaitingLeaseStart ? '1' : '0'}|${vm.ops?.last_run?.run_id ?? ''}|${vm.ops?.last_run?.status ?? ''}`;
    if (
      this.lastKpiOverview === vm.overview &&
      this.lastKpiProject === vm.filter.project &&
      this.lastKpiModeKey === modeKey
    ) {
      return;
    }
    this.lastKpiOverview = vm.overview;
    this.lastKpiProject = vm.filter.project;
    this.lastKpiModeKey = modeKey;
    const ov = vm.overview;
    if (!ov) {
      this.kpiEl.innerHTML = `
        <div class="kpi-grid">
          <div class="kpi-card"><div class="kpi-header">有效记忆总量</div><div class="kpi-value">—</div><div class="kpi-sub">加载中…</div></div>
          <div class="kpi-card"><div class="kpi-header">累计精确召回</div><div class="kpi-value">—</div><div class="kpi-sub">加载中…</div></div>
          <div class="kpi-card"><div class="kpi-header">开场摘要预算</div><div class="kpi-value">—</div><div class="kpi-sub">加载中…</div></div>
          <div class="kpi-card"><div class="kpi-header">后台整理状态</div><div class="kpi-value">—</div><div class="kpi-sub">加载中…</div></div>
        </div>
      `;
      return;
    }

    const topProjects = [...ov.projects]
      .sort((a, b) => b.active_count - a.active_count)
      .slice(0, 4);

    const topRecalled = ov.top_recalled.slice(0, 2);
    const summaryBars = pickSummaryBars(ov.summaries);

    const lastCons = ov.last_consolidation;
    const lastConsText = lastCons?.finished_at
      ? `${formatRelativeTime(lastCons.finished_at)} · 处理 ${formatNumber(lastCons.sessions_processed)} 条`
      : '暂无整理记录';

    this.kpiEl.innerHTML = `
      <div class="kpi-grid">
        <div class="kpi-card">
          <div class="kpi-header">
            <span>有效记忆总量</span>
            <span class="badge badge-info">重要 ${formatNumber(ov.important_memories)}</span>
          </div>
          <div class="kpi-value-row">
            <span class="kpi-value">${formatNumber(ov.active_memories)}</span>
            <span class="kpi-sub">回收站 ${formatNumber(ov.deleted_memories)}</span>
          </div>
          <div class="kpi-chips">
            ${
              topProjects.length > 0
                ? topProjects
                    .map(
                      (p) =>
                        `<button type="button" class="chip-btn ${
                          vm.filter.project === p.name ? 'active' : ''
                        }" data-kpi-project="${escapeHtml(p.name)}" title="按项目 ${escapeHtml(
                          p.name,
                        )} 筛选 (${p.active_count} 条)">${escapeHtml(p.name)} · ${formatNumber(
                          p.active_count,
                        )}</button>`,
                    )
                    .join('')
                : `<span class="kpi-sub">暂无项目分布</span>`
            }
          </div>
        </div>

        <div class="kpi-card">
          <div class="kpi-header">
            <span>累计精确召回</span>
            <span class="badge badge-neutral">搜索热度 ${formatNumber(ov.total_search_hits)}</span>
          </div>
          <div class="kpi-value-row">
            <span class="kpi-value">${formatNumber(ov.total_exact_recalls)}</span>
            <span class="kpi-sub">单条 get / timeline 计次</span>
          </div>
          <div class="kpi-chips">
            ${
              topRecalled.length > 0
                ? topRecalled
                    .map(
                      (r) =>
                        `<button type="button" class="chip-btn" data-kpi-memory="${r.id}" title="${escapeHtml(
                          r.title,
                        )} (${r.usage_count} 次)">${r.pinned ? '★ ' : ''}${escapeHtml(r.title)} · ${formatNumber(
                          r.usage_count,
                        )}</button>`,
                    )
                    .join('')
                : `<span class="kpi-sub">暂无高频召回条目</span>`
            }
          </div>
        </div>

        <div class="kpi-card">
          <div class="kpi-header">
            <span>开场摘要预算</span>
            <span class="kpi-sub">memory_summary.md</span>
          </div>
          ${
            summaryBars.length > 0
              ? summaryBars
                  .map((s) => {
                    const bytesOver = s.exists && s.bytes !== undefined && s.bytes >= 10_000;
                    const isOver = s.over_budget || bytesOver;
                    const ratio = pct(s.est_tokens, s.max_tokens);
                    const tone = budgetTone(s.est_tokens, s.max_tokens, isOver);
                    return `
                      <div class="budget-row" title="${escapeHtml(s.label)}: ${s.chars}/${s.max_chars} 字符 · ${
                        s.est_tokens
                      }/${s.max_tokens} tokens · 注入 ${s.injection_count} 次">
                        <div class="budget-meta">
                          <span class="budget-label">${escapeHtml(s.label)} ${
                            s.exists
                              ? s.valid_v1
                                ? '<span class="badge badge-success" style="padding:0 5px;font-size:10px;">v1</span>'
                                : '<span class="badge badge-warning" style="padding:0 5px;font-size:10px;" title="v1 / 4 标题格式异常">格式异常</span>'
                              : '<span class="badge badge-neutral" style="padding:0 5px;font-size:10px;">未建</span>'
                          }${
                            isOver
                              ? ' <span class="badge badge-danger" style="padding:0 5px;font-size:10px;">超限</span>'
                              : ''
                          }</span>
                          <span class="mono">${formatNumber(s.est_tokens)}/${formatNumber(
                            s.max_tokens,
                          )}t · 注入 ${formatNumber(s.injection_count)}</span>
                        </div>
                        <div class="progress-track">
                          <div class="progress-fill ${tone}" style="width: ${ratio}%"></div>
                        </div>
                      </div>
                    `;
                  })
                  .join('')
              : `<div class="kpi-sub">暂无已生成的开场摘要</div>`
          }
        </div>

        <div class="kpi-card">
          <div class="kpi-header">
            <span>后台整理积压</span>
            <span class="badge ${ov.auto_consolidate_enabled ? 'badge-success' : 'badge-neutral'}">${
              ov.auto_consolidate_enabled ? '自动已开启' : '自动已暂停'
            }</span>
          </div>
          <div class="kpi-value-row">
            <span class="kpi-value">${formatNumber(ov.backlog_sessions)}</span>
            <span class="kpi-sub">待整理会话</span>
          </div>
          ${
            vm.ops?.phase1_backend === 'gateway'
              ? `<div class="kpi-sub" title="无头网关直连模式（复用 Phase 1 / Phase 2 网关模型）&#10;Phase 2 模型: ${escapeHtml(
                  vm.ops.phase2_model || '—',
                )}&#10;手动降级模型: ${escapeHtml(ov.manual_model)}">网关无头 · P2: ${escapeHtml(
                  vm.ops.phase2_model || '—',
                )}</div>`
              : `<div class="kpi-sub" title="自动整理模型: ${escapeHtml(ov.auto_model)}&#10;手动整理模型: ${escapeHtml(
                  ov.manual_model,
                )}">模型: ${escapeHtml(ov.auto_model)}</div>`
          }
          <div class="kpi-sub" title="${escapeHtml(lastCons?.finished_at || '')}">${escapeHtml(lastConsText)}${
            lastCons?.commit_sha ? ` · <span class="mono">${escapeHtml(lastCons.commit_sha.slice(0, 7))}</span>` : ''
          }</div>
          ${
            vm.ops?.active_lease
              ? `<div class="kpi-sub kpi-sub-info">后台整理中 · ${escapeHtml(vm.ops.active_lease.status)}</div>`
              : vm.awaitingLeaseStart
                ? `<div class="kpi-sub kpi-sub-info">后台整理启动中…</div>`
                : vm.ops?.last_run?.status === 'failed'
                  ? `<div class="kpi-sub kpi-sub-danger" title="${escapeHtml(vm.ops.last_run.error_message || '')}">最近尝试失败 (${escapeHtml(
                      formatRelativeTime(vm.ops.last_run.finished_at || vm.ops.last_run.started_at),
                    )}) · 见下方详情</div>`
                  : ''
          }
        </div>
      </div>
    `;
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
            `<option value="${escapeHtml(p.name)}">${escapeHtml(p.name)} (${formatNumber(
              p.active_count,
            )}${p.search_hits > 0 ? ` · 搜${formatNumber(p.search_hits)}` : ''})</option>`,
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
                <button type="button" class="btn btn-sm btn-primary" data-bulk-restore>${ICONS.restore}批量恢复</button>
                <button type="button" class="btn btn-sm btn-danger" data-bulk-hard-delete>${ICONS.trash}批量永久清空</button>
              `
              : `
                <button type="button" class="btn btn-sm" data-bulk-pin>${ICONS.pinFilled}批量置顶</button>
                <button type="button" class="btn btn-sm" data-bulk-unpin>${ICONS.pin}取消置顶</button>
                <button type="button" class="btn btn-sm btn-danger" data-bulk-soft-delete>${ICONS.trash}批量移入回收站</button>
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
          <div class="banner banner-danger" style="margin:0;">${ICONS.warning}<span>${escapeHtml(vm.listError)}</span></div>
        </div>
      `;
      return;
    }

    if (vm.listLoading && !vm.list) {
      this.tableEl.innerHTML = `
        <div class="empty-state">
          <div class="empty-title">正在加载记忆列表…</div>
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
          <div class="empty-title">${vm.filter.deleted_only ? '回收站为空' : '未找到匹配的记忆条目'}</div>
          <div>${
            vm.filter.deleted_only
              ? '软删除的记忆会暂存在此处，可随时恢复或永久清空。'
              : '可尝试放宽搜索词、项目或筛选条件。'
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
        const timeTooltip = `存入: ${item.created_at}\n更新: ${item.updated_at}${
          item.deleted_at ? `\n删除: ${item.deleted_at}` : ''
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
                  ${item.is_important ? `<span class="badge badge-info" style="padding:0 5px;font-size:10px;">重要</span>` : ''}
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
              <div class="cell-badges">
                <span class="badge badge-neutral">${escapeHtml(item.project || 'global')}</span>
                <span class="badge ${typeToneClass(item.mem_type)}">${escapeHtml(typeLabel(item.mem_type))}</span>
              </div>
            </td>
            <td class="cell-time" title="${escapeHtml(timeTooltip)}">
              ${escapeHtml(formatLocalTime(item.created_at))}
              ${
                item.revision_count > 1
                  ? `<span class="cell-time-sub">v${item.revision_count} · ${escapeHtml(
                      formatRelativeTime(item.updated_at),
                    )}</span>`
                  : ''
              }
            </td>
            <td>
              <div class="usage-cell" title="${escapeHtml(
                item.last_usage ? `最近召回: ${item.last_usage}` : '尚未精确召回',
              )}">
                <span class="usage-count ${item.usage_count > 0 ? 'hot' : ''}">${formatNumber(item.usage_count)}</span>
                <span class="muted" style="font-size:11.5px;">${escapeHtml(formatRelativeTime(item.last_usage))}</span>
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
      <div class="table-scroll" style="${vm.listLoading ? 'opacity:0.65;' : ''}">
        <table class="data-table">
          <thead>
            <tr>
              <th class="col-check">
                <input type="checkbox" data-check-all ${allChecked ? 'checked' : ''} aria-label="全选本页" />
              </th>
              <th class="col-pin" title="置顶">置顶</th>
              <th>标题 / 主题</th>
              <th>项目 / 类型</th>
              <th>存入时间</th>
              <th>召回次数</th>
              <th class="col-actions">操作</th>
            </tr>
          </thead>
          <tbody>${rowsHtml}</tbody>
        </table>
      </div>
      <div class="pagination">
        <span>第 ${formatNumber(start)}–${formatNumber(end)} 条 / 共 ${formatNumber(total)} 条</span>
        <div class="pagination-controls">
          <button type="button" class="btn btn-sm" data-page-prev ${hasPrev ? '' : 'disabled'}>上一页</button>
          <span class="muted">第 ${currentPage} / ${totalPages} 页</span>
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
