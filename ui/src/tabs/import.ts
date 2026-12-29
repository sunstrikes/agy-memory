import type {
  ExternalScanReport,
  ExternalSessionItem,
  ExternalSourceKind,
  ExternalSourceStats,
  OpsStatus,
} from '../types';
import {
  escapeHtml,
  formatBytes,
  formatLocalTime,
  formatNumber,
  formatRelativeTime,
  ICONS,
} from '../utils';

export interface ImportFilterState {
  source: '' | ExternalSourceKind;
  days: number;
  status_filter: string;
  target_repo: string;
  query: string;
  include_archived: boolean;
  batch_limit: number;
  limit: number;
  offset: number;
}

export interface ImportTabCallbacks {
  onFilterChange: (patch: Partial<ImportFilterState>, resetOffset?: boolean) => void;
  onQueryInput: (query: string) => void;
  onPageChange: (nextOffset: number) => void;
  onToggleSelect: (conversationId: string, checked: boolean) => void;
  onToggleSelectAll: (conversationIds: string[], checked: boolean) => void;
  onClearSelection: () => void;
  onPreviewSession: (item: ExternalSessionItem) => void;
  onImportSelected: (sessionIds: string[]) => void;
  onImportBatch: () => void;
  onReleaseLease: (runId: string) => void;
  onOpenConfigExternal: () => void;
}

export interface ImportViewModel {
  report: ExternalScanReport | null;
  ops: OpsStatus | null;
  loading: boolean;
  error: string | null;
  triggeringImport: boolean;
  awaitingLeaseStart: boolean;
  releasingLease: boolean;
  filter: ImportFilterState;
  selectedIds: Set<string>;
}

function sourceTagClass(kind: ExternalSourceKind): string {
  switch (kind) {
    case 'claude_code':
      return 'tag-accent';
    case 'dsh':
      return 'tag-jade';
    case 'codex':
      return 'tag-brass';
  }
}

function importStatusMeta(status: string): { label: string; cls: string } {
  switch (status) {
    case 'new':
      return { label: '待导入', cls: 'tag-accent' };
    case 'updated':
      return { label: '有更新', cls: 'tag-brass' };
    case 'too_recent':
      return { label: '刚活跃', cls: 'tag-brass' };
    case 'imported':
      return { label: '已导入', cls: 'tag-jade' };
    case 'forgotten':
      return { label: '已遗忘', cls: 'tag-crimson' };
    case 'active':
      return { label: '运行中', cls: 'tag-crimson' };
    case 'failed':
      return { label: '失败待重试', cls: 'tag-crimson' };
    case 'failed_max':
      return { label: '已达重试上限', cls: 'tag-crimson' };
    case 'cooldown':
      return { label: '退避冷却', cls: 'tag-neutral' };
    default:
      return { label: status, cls: 'tag-neutral' };
  }
}

function isSelectable(item: ExternalSessionItem): boolean {
  if (item.active_lock) return false;
  return (
    item.import_status === 'new' ||
    item.import_status === 'updated' ||
    item.import_status === 'too_recent' ||
    item.import_status === 'failed'
  );
}

export class ImportTabView {
  private container: HTMLElement | null = null;
  private callbacks: ImportTabCallbacks;
  private lastVm: ImportViewModel | null = null;
  private itemById = new Map<string, ExternalSessionItem>();

  constructor(callbacks: ImportTabCallbacks) {
    this.callbacks = callbacks;
  }

  mount(container: HTMLElement, vm: ImportViewModel): void {
    this.container = container;
    this.update(vm);
  }

  update(vm: ImportViewModel): void {
    this.lastVm = vm;
    this.render();
  }

  private renderSourceCard(s: ExternalSourceStats, activeSource: '' | ExternalSourceKind): string {
    const selected = activeSource === s.source_kind;
    const rootsTitle = s.roots.join('\n');
    return `
      <button
        type="button"
        class="import-source-card ${selected ? 'is-active' : ''}"
        data-imp-source-card="${escapeHtml(s.source_kind)}"
        title="${escapeHtml(rootsTitle)}"
      >
        <div class="import-source-card-head">
          <span class="import-source-name">${escapeHtml(s.label)}</span>
          <div class="cell-tags">
            <span class="tag ${s.roots_exist ? 'tag-jade' : 'tag-neutral'}">${
              s.roots_exist ? '已发现' : '未找到目录'
            }</span>
            <span class="tag ${s.enabled_for_auto ? 'tag-accent' : 'tag-neutral'}">${
              s.enabled_for_auto ? '自动纳管:开' : '自动纳管:关'
            }</span>
          </div>
        </div>
        <div class="import-source-metrics">
          <div class="import-metric">
            <span class="import-metric-val">${formatNumber(s.pending_count)}</span>
            <span class="import-metric-label">待导入</span>
          </div>
          <div class="import-metric">
            <span class="import-metric-val">${formatNumber(s.imported_count)}</span>
            <span class="import-metric-label">已导入</span>
          </div>
          <div class="import-metric">
            <span class="import-metric-val">${formatNumber(s.total_files)}</span>
            <span class="import-metric-label">文件总数</span>
          </div>
        </div>
        <div class="import-source-foot muted">
          新增 ${formatNumber(s.new_count)} · 更新 ${formatNumber(s.updated_count)}${
            s.active_count > 0 ? ` · 活跃 ${formatNumber(s.active_count)}` : ''
          }${s.skipped_count > 0 ? ` · 已跳过 ${formatNumber(s.skipped_count)}` : ''}
        </div>
      </button>
    `;
  }

  private render(): void {
    if (!this.container || !this.lastVm) return;
    const prevSearch = this.container.querySelector<HTMLInputElement>('[data-imp-search]');
    const restoreSearchFocus = Boolean(prevSearch && document.activeElement === prevSearch);
    const prevSelStart = restoreSearchFocus ? prevSearch?.selectionStart ?? null : null;
    const prevSelEnd = restoreSearchFocus ? prevSearch?.selectionEnd ?? null : null;
    const vm = this.lastVm;
    const report = vm.report;
    const f = vm.filter;
    const ops = vm.ops;
    const isGateway = ops?.phase1_backend === 'gateway';
    const lease = ops?.active_lease ?? null;
    const busy = vm.triggeringImport || vm.awaitingLeaseStart || Boolean(lease);

    this.itemById.clear();
    const items = report?.items ?? [];
    for (const it of items) {
      this.itemById.set(it.conversation_id, it);
    }

    const selectablePageIds = items.filter(isSelectable).map((it) => it.conversation_id);
    const allPageSelected =
      selectablePageIds.length > 0 && selectablePageIds.every((id) => vm.selectedIds.has(id));
    const somePageSelected =
      !allPageSelected && selectablePageIds.some((id) => vm.selectedIds.has(id));

    const sourceCardsHtml =
      report && report.sources.length > 0
        ? `<section class="import-source-grid" aria-label="外部会话源概览">
            ${report.sources.map((s) => this.renderSourceCard(s, f.source)).join('')}
          </section>`
        : '';

    const statusBannerHtml = lease
      ? `<div class="banner banner-info">
          <span>后台正在执行整理/导入任务 <span class="mono">${escapeHtml(lease.run_id)}</span>（${escapeHtml(
            lease.status,
          )}），完成后将自动刷新列表。</span>
          <button type="button" class="btn btn-sm" data-imp-release-lease="${escapeHtml(lease.run_id)}" ${
            vm.releasingLease ? 'disabled' : ''
          }>${vm.releasingLease ? '释放中…' : '中止并释放租约'}</button>
        </div>`
      : vm.awaitingLeaseStart
        ? `<div class="banner banner-info"><span>已派发后台导入进程，正在等待租约建立…</span></div>`
        : ops && !isGateway
          ? `<div class="banner banner-warning">
              ${ICONS.warning}
              <span>当前处于 <strong>native</strong> 模式：你可以在此快扫和预览外部会话；如需在面板内一键导入，请前往「设置」切换 Phase 1 为 <strong>gateway</strong> 模式，或在终端运行 <span class="mono">agy-memory import run --prepare-only</span> 后在聊天中执行 <span class="mono">/consolidate-memory</span>。</span>
              <button type="button" class="btn btn-sm" data-imp-goto-config>前往设置</button>
            </div>`
          : '';

    const repoOptions = [
      `<option value="" ${f.target_repo === '' ? 'selected' : ''}>全部仓库与 global</option>`,
      `<option value="global" ${f.target_repo === 'global' ? 'selected' : ''}>仅 global（无仓库归属）</option>`,
      ...(report?.repos ?? []).map(
        (r) =>
          `<option value="${escapeHtml(r)}" ${f.target_repo === r ? 'selected' : ''}>${escapeHtml(
            r,
          )}</option>`,
      ),
    ].join('');

    const total = report?.total_matched ?? 0;
    const rangeStart = total === 0 ? 0 : f.offset + 1;
    const rangeEnd = Math.min(total, f.offset + items.length);
    const hasPrev = f.offset > 0;
    const hasNext = f.offset + items.length < total;

    const tableBodyHtml = vm.error
      ? `<div class="empty-state"><div class="banner banner-danger">${ICONS.warning}<span>${escapeHtml(
          vm.error,
        )}</span></div></div>`
      : vm.loading && !report
        ? `<div class="empty-state"><div class="empty-title">正在快扫 Claude Code / DSH / Codex 会话…</div><div class="empty-desc">仅读取会话头尾元数据并写入本地指纹缓存，不消耗模型 Token。</div></div>`
        : items.length === 0
          ? `<div class="empty-state">
              <div class="empty-title">当前筛选条件下没有匹配的外部会话</div>
              <div class="empty-desc">可放宽时间窗口（如切换为「全部历史」）、切换状态筛选为「全部」，或在「设置 -> 外部会话源」核对目录路径。</div>
            </div>`
          : `
            <div class="table-wrap">
              <table class="ledger-table">
                <thead>
                  <tr>
                    <th class="col-check">
                      <input type="checkbox" data-imp-select-all aria-label="全选当前页" ${
                        allPageSelected ? 'checked' : ''
                      } ${selectablePageIds.length === 0 ? 'disabled' : ''} />
                    </th>
                    <th>来源</th>
                    <th>会话标题与元信息</th>
                    <th>归属作用域</th>
                    <th>更新时间</th>
                    <th>状态</th>
                    <th class="col-actions">操作</th>
                  </tr>
                </thead>
                <tbody>
                  ${items
                    .map((it) => {
                      const canSelect = isSelectable(it);
                      const checked = vm.selectedIds.has(it.conversation_id);
                      const st = importStatusMeta(it.import_status);
                      return `
                        <tr class="ledger-row ${checked ? 'is-selected' : ''}" data-imp-row="${escapeHtml(
                          it.conversation_id,
                        )}">
                          <td class="col-check">
                            <input
                              type="checkbox"
                              data-imp-check="${escapeHtml(it.conversation_id)}"
                              ${checked ? 'checked' : ''}
                              ${canSelect ? '' : 'disabled'}
                              aria-label="选择会话 ${escapeHtml(it.title)}"
                            />
                          </td>
                          <td>
                            <span class="tag ${sourceTagClass(it.source_kind)}">${escapeHtml(
                              it.source_label,
                            )}</span>
                          </td>
                          <td class="col-title">
                            <button
                              type="button"
                              class="row-title-btn"
                              data-imp-preview="${escapeHtml(it.conversation_id)}"
                            >${escapeHtml(it.title)}</button>
                            <div class="row-sub mono">
                              <span>${escapeHtml(it.conversation_id)}</span>
                              ${
                                it.git_branch
                                  ? `<span>· ${escapeHtml(it.git_branch)}</span>`
                                  : ''
                              }
                              <span>· ${escapeHtml(formatBytes(it.size_bytes))}</span>
                            </div>
                          </td>
                          <td>
                            <span class="tag tag-neutral mono" title="${escapeHtml(
                              it.cwd || 'global',
                            )}">${escapeHtml(it.repo_id || 'global')}</span>
                          </td>
                          <td class="col-time" title="${escapeHtml(
                            formatLocalTime(it.updated_at, true),
                          )}">
                            ${escapeHtml(formatRelativeTime(it.updated_at))}
                          </td>
                          <td>
                            <span class="tag ${st.cls}" title="${escapeHtml(
                              it.last_error || st.label,
                            )}">${escapeHtml(st.label)}</span>
                          </td>
                          <td class="col-actions">
                            <button
                              type="button"
                              class="btn btn-sm"
                              data-imp-preview="${escapeHtml(it.conversation_id)}"
                            >${ICONS.eye}<span>预览</span></button>
                          </td>
                        </tr>
                      `;
                    })
                    .join('')}
                </tbody>
              </table>
            </div>
            <div class="pagination">
              <span class="muted">显示第 ${formatNumber(rangeStart)}–${formatNumber(
                rangeEnd,
              )} 条，共 ${formatNumber(total)} 条</span>
              <div class="row-actions">
                <button type="button" class="btn btn-sm" data-imp-prev ${hasPrev ? '' : 'disabled'}>上一页</button>
                <button type="button" class="btn btn-sm" data-imp-next ${hasNext ? '' : 'disabled'}>下一页</button>
              </div>
            </div>
          `;

    this.container.innerHTML = `
      ${sourceCardsHtml}
      ${statusBannerHtml}

      <div class="toolbar" data-imp-toolbar>
        <div class="search-box">
          <span class="search-icon">${ICONS.search}</span>
          <input
            type="text"
            class="search-input"
            data-imp-search
            value="${escapeHtml(f.query)}"
            placeholder="搜索标题、会话 ID、仓库或分支…"
            autocomplete="off"
          />
          ${
            f.query
              ? `<button type="button" class="search-clear" data-imp-search-clear aria-label="清空搜索">×</button>`
              : ''
          }
        </div>
        <select class="select-input" data-imp-source aria-label="按外部源筛选">
          <option value="" ${f.source === '' ? 'selected' : ''}>全部来源</option>
          <option value="claude_code" ${f.source === 'claude_code' ? 'selected' : ''}>Claude Code</option>
          <option value="dsh" ${f.source === 'dsh' ? 'selected' : ''}>DSH</option>
          <option value="codex" ${f.source === 'codex' ? 'selected' : ''}>Codex</option>
        </select>
        <select class="select-input" data-imp-days aria-label="时间范围">
          <option value="7" ${f.days === 7 ? 'selected' : ''}>最近 7 天</option>
          <option value="30" ${f.days === 30 ? 'selected' : ''}>最近 30 天</option>
          <option value="90" ${f.days === 90 ? 'selected' : ''}>最近 90 天</option>
          <option value="0" ${f.days === 0 ? 'selected' : ''}>全部历史</option>
        </select>
        <select class="select-input" data-imp-status aria-label="导入状态">
          <option value="pending" ${f.status_filter === 'pending' ? 'selected' : ''}>待导入（含更新）</option>
          <option value="new" ${f.status_filter === 'new' ? 'selected' : ''}>仅新增</option>
          <option value="updated" ${f.status_filter === 'updated' ? 'selected' : ''}>仅有更新</option>
          <option value="imported" ${f.status_filter === 'imported' ? 'selected' : ''}>已导入</option>
          <option value="failed" ${f.status_filter === 'failed' ? 'selected' : ''}>失败 / 冷却</option>
          <option value="forgotten" ${f.status_filter === 'forgotten' ? 'selected' : ''}>已遗忘</option>
          <option value="active" ${f.status_filter === 'active' ? 'selected' : ''}>运行中</option>
          <option value="all" ${f.status_filter === 'all' ? 'selected' : ''}>全部状态</option>
        </select>
        <select class="select-input" data-imp-repo aria-label="按仓库筛选">${repoOptions}</select>
        <label class="filter-toggle ${f.include_archived ? 'active' : ''}" title="是否包含 ~/.codex/archived_sessions/">
          <input type="checkbox" data-imp-archived style="display:none;" ${f.include_archived ? 'checked' : ''} />
          <span>Codex 归档</span>
        </label>
      </div>

      <div class="bulk-bar import-action-bar">
        <div class="row-actions">
          <button
            type="button"
            class="btn btn-primary"
            data-imp-run-selected
            ${vm.selectedIds.size === 0 || busy || !isGateway ? 'disabled' : ''}
            title="显式勾选会话将豁免 10 分钟空闲冷却（仍拦截 DSH 运行中锁）"
          >
            ${ICONS.importIcon}<span>导入已勾选 (${formatNumber(vm.selectedIds.size)})</span>
          </button>
          ${
            vm.selectedIds.size > 0
              ? `<button type="button" class="btn btn-sm" data-imp-clear-sel>清空勾选</button>`
              : ''
          }
        </div>
        <div class="row-actions">
          <label class="form-inline muted" for="imp-batch-limit">
            <span>单批上限</span>
            <input
              id="imp-batch-limit"
              type="number"
              min="1"
              max="200"
              class="text-input input-narrow"
              data-imp-batch-limit
              value="${f.batch_limit}"
            />
          </label>
          <button
            type="button"
            class="btn"
            data-imp-run-batch
            ${busy || !isGateway ? 'disabled' : ''}
            title="按当前来源/时间窗/仓库条件在后台批量导入一批（遵守空闲冷却）"
          >
            ${vm.triggeringImport ? '正在启动…' : `按当前筛选导入一批 (≤${f.batch_limit})`}
          </button>
        </div>
      </div>

      <div class="ledger-panel">${tableBodyHtml}</div>
    `;

    const selAllEl = this.container.querySelector<HTMLInputElement>('[data-imp-select-all]');
    if (selAllEl) {
      selAllEl.indeterminate = somePageSelected;
    }

    this.bindEvents(selectablePageIds);

    if (restoreSearchFocus) {
      const nextSearch = this.container.querySelector<HTMLInputElement>('[data-imp-search]');
      if (nextSearch) {
        nextSearch.focus();
        if (prevSelStart !== null && prevSelEnd !== null) {
          try {
            nextSearch.setSelectionRange(prevSelStart, prevSelEnd);
          } catch {
            // ignore unsupported input selection ranges
          }
        }
      }
    }
  }

  private bindEvents(selectablePageIds: string[]): void {
    if (!this.container || !this.lastVm) return;
    const vm = this.lastVm;

    this.container
      .querySelectorAll<HTMLButtonElement>('[data-imp-source-card]')
      .forEach((btn) => {
        btn.addEventListener('click', () => {
          const kind = btn.dataset.impSourceCard as ExternalSourceKind;
          const next = vm.filter.source === kind ? '' : kind;
          this.callbacks.onFilterChange({ source: next }, true);
        });
      });

    this.container
      .querySelector<HTMLInputElement>('[data-imp-search]')
      ?.addEventListener('input', (e) => {
        this.callbacks.onQueryInput((e.target as HTMLInputElement).value);
      });

    this.container
      .querySelector('[data-imp-search-clear]')
      ?.addEventListener('click', () => {
        this.callbacks.onFilterChange({ query: '' }, true);
      });

    this.container
      .querySelector<HTMLSelectElement>('[data-imp-source]')
      ?.addEventListener('change', (e) => {
        const val = (e.target as HTMLSelectElement).value as '' | ExternalSourceKind;
        this.callbacks.onFilterChange({ source: val }, true);
      });

    this.container
      .querySelector<HTMLSelectElement>('[data-imp-days]')
      ?.addEventListener('change', (e) => {
        const val = Number((e.target as HTMLSelectElement).value);
        this.callbacks.onFilterChange({ days: Number.isFinite(val) ? val : 30 }, true);
      });

    this.container
      .querySelector<HTMLSelectElement>('[data-imp-status]')
      ?.addEventListener('change', (e) => {
        this.callbacks.onFilterChange(
          { status_filter: (e.target as HTMLSelectElement).value },
          true,
        );
      });

    this.container
      .querySelector<HTMLSelectElement>('[data-imp-repo]')
      ?.addEventListener('change', (e) => {
        this.callbacks.onFilterChange(
          { target_repo: (e.target as HTMLSelectElement).value },
          true,
        );
      });

    this.container
      .querySelector<HTMLInputElement>('[data-imp-archived]')
      ?.addEventListener('change', (e) => {
        this.callbacks.onFilterChange(
          { include_archived: (e.target as HTMLInputElement).checked },
          true,
        );
      });

    this.container
      .querySelector<HTMLInputElement>('[data-imp-batch-limit]')
      ?.addEventListener('change', (e) => {
        const raw = Number((e.target as HTMLInputElement).value);
        const clamped = Number.isFinite(raw) ? Math.max(1, Math.min(200, Math.trunc(raw))) : 20;
        this.callbacks.onFilterChange({ batch_limit: clamped }, false);
      });

    this.container
      .querySelector<HTMLInputElement>('[data-imp-select-all]')
      ?.addEventListener('change', (e) => {
        this.callbacks.onToggleSelectAll(
          selectablePageIds,
          (e.target as HTMLInputElement).checked,
        );
      });

    this.container
      .querySelectorAll<HTMLInputElement>('[data-imp-check]')
      .forEach((cb) => {
        cb.addEventListener('change', () => {
          const id = cb.dataset.impCheck;
          if (id) this.callbacks.onToggleSelect(id, cb.checked);
        });
      });

    this.container
      .querySelectorAll<HTMLElement>('[data-imp-preview]')
      .forEach((btn) => {
        btn.addEventListener('click', () => {
          const id = btn.dataset.impPreview;
          const item = id ? this.itemById.get(id) : undefined;
          if (item) this.callbacks.onPreviewSession(item);
        });
      });

    this.container
      .querySelector('[data-imp-run-selected]')
      ?.addEventListener('click', () => {
        const ids = Array.from(vm.selectedIds);
        if (ids.length > 0) this.callbacks.onImportSelected(ids);
      });

    this.container
      .querySelector('[data-imp-clear-sel]')
      ?.addEventListener('click', () => {
        this.callbacks.onClearSelection();
      });

    this.container
      .querySelector('[data-imp-run-batch]')
      ?.addEventListener('click', () => {
        this.callbacks.onImportBatch();
      });

    this.container
      .querySelector<HTMLButtonElement>('[data-imp-release-lease]')
      ?.addEventListener('click', (e) => {
        const runId = (e.currentTarget as HTMLButtonElement).dataset.impReleaseLease;
        if (runId) this.callbacks.onReleaseLease(runId);
      });

    this.container
      .querySelector('[data-imp-goto-config]')
      ?.addEventListener('click', () => {
        this.callbacks.onOpenConfigExternal();
      });

    this.container.querySelector('[data-imp-prev]')?.addEventListener('click', () => {
      this.callbacks.onPageChange(Math.max(0, vm.filter.offset - vm.filter.limit));
    });

    this.container.querySelector('[data-imp-next]')?.addEventListener('click', () => {
      this.callbacks.onPageChange(vm.filter.offset + vm.filter.limit);
    });
  }
}
