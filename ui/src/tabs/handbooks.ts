import type { ConsolidationRunItem, HandbooksResponse, RolloutSummaryItem } from '../types';
import {
  budgetTone,
  escapeHtml,
  formatBytes,
  formatLocalTime,
  formatNumber,
  formatRelativeTime,
  ICONS,
  pct,
  renderMarkdown,
} from '../utils';

export interface HandbooksTabCallbacks {
  onSelectScope: (scope: string) => void;
  onPreviewRollout: (relPath: string) => void;
  onDeleteRollout: (item: RolloutSummaryItem) => void;
  onAddNote: (slug: string, content: string) => Promise<void>;
  onDeleteNote: (filename: string) => Promise<void>;
  onResetScope: (scope: string) => void;
}

export interface HandbooksViewModel {
  data: HandbooksResponse | null;
  loading: boolean;
  error: string | null;
}

type HandbookSection = 'summary' | 'notes' | 'rollouts' | 'audit';

export class HandbooksTabView {
  private container: HTMLElement | null = null;
  private callbacks: HandbooksTabCallbacks;
  private activeSection: HandbookSection = 'summary';
  private summaryRaw = false;
  private noteError: string | null = null;
  private lastVm: HandbooksViewModel | null = null;

  constructor(callbacks: HandbooksTabCallbacks) {
    this.callbacks = callbacks;
  }

  mount(container: HTMLElement, vm: HandbooksViewModel): void {
    this.container = container;
    this.update(vm);
  }

  update(vm: HandbooksViewModel): void {
    this.lastVm = vm;
    if (!this.container) return;

    if (vm.error) {
      this.container.innerHTML = `
        <div class="banner banner-danger">${ICONS.warning}<span>${escapeHtml(vm.error)}</span></div>
      `;
      return;
    }

    if (vm.loading && !vm.data) {
      this.container.innerHTML = `
        <div class="ledger-panel"><div class="empty-state"><div class="empty-title">正在读取双层手册…</div></div></div>
      `;
      return;
    }

    const data = vm.data;
    if (!data) {
      this.container.innerHTML = `
        <div class="ledger-panel"><div class="empty-state"><div class="empty-title">暂无手册数据</div></div></div>
      `;
      return;
    }

    const currentScopeItem = data.scopes.find((s) => s.scope === data.selected_scope);
    const scopeHeading =
      data.selected_scope === 'global'
        ? '全局记忆手册'
        : currentScopeItem?.label || data.selected_scope;
    const notes = data.ad_hoc_notes ?? [];
    const resetLabel = data.selected_scope === 'global' ? '重置全局记忆' : '清除该项目记忆';

    this.container.innerHTML = `
      <div class="handbook-layout ${vm.loading ? 'is-loading' : ''}">
        <aside class="scope-sidebar" aria-label="手册作用域目录">
          <div class="scope-sidebar-head">
            <span>作用域目录</span>
            <span class="num muted">${data.scopes.length}</span>
          </div>
          <div class="scope-list">
            ${data.scopes
              .map(
                (s) => `
                <button
                  type="button"
                  class="scope-item ${s.scope === data.selected_scope ? 'active' : ''}"
                  data-hb-scope="${escapeHtml(s.scope)}"
                  title="${escapeHtml(s.label)} (${escapeHtml(s.scope)})，开场摘要：${s.has_summary ? '已建立' : '未建立'}，归档：${s.rollout_count} 份"
                >
                  <span class="scope-item-label">
                    <span class="scope-dot ${s.has_summary ? 'has-doc' : ''}" aria-hidden="true"></span>
                    <span class="scope-name">${escapeHtml(s.label)}</span>
                  </span>
                  <span class="scope-count">${formatNumber(s.rollout_count)}</span>
                </button>
              `,
              )
              .join('')}
          </div>
          <div class="scope-danger-zone">
            <span class="scope-danger-hint">仅作用于当前选定作用域</span>
            <button type="button" class="btn btn-sm btn-danger" data-hb-reset-scope>${ICONS.trash}${resetLabel}</button>
          </div>
        </aside>

        <section class="handbook-workspace">
          <header class="handbook-masthead">
            <div class="handbook-title-row">
              <h2 class="handbook-scope-heading">${escapeHtml(scopeHeading)}</h2>
              <span class="handbook-scope-path mono">${escapeHtml(data.memory_summary.rel_path)}</span>
            </div>
            <div class="subtabs" role="tablist" aria-label="手册子视图">
              <button type="button" class="subtab-btn ${this.activeSection === 'summary' ? 'active' : ''}" role="tab" aria-selected="${
                this.activeSection === 'summary'
              }" data-hb-section="summary">
                <span>开场摘要</span>
              </button>
              <button type="button" class="subtab-btn ${this.activeSection === 'notes' ? 'active' : ''}" role="tab" aria-selected="${
                this.activeSection === 'notes'
              }" data-hb-section="notes">
                <span>Ad-hoc 笔记</span>
                <span class="subtab-count">${notes.length}</span>
              </button>
              <button type="button" class="subtab-btn ${this.activeSection === 'rollouts' ? 'active' : ''}" role="tab" aria-selected="${
                this.activeSection === 'rollouts'
              }" data-hb-section="rollouts">
                <span>会话归档</span>
                <span class="subtab-count">${formatNumber(data.rollouts.length)}</span>
              </button>
              <button type="button" class="subtab-btn ${this.activeSection === 'audit' ? 'active' : ''}" role="tab" aria-selected="${
                this.activeSection === 'audit'
              }" data-hb-section="audit">
                <span>整理审计</span>
                <span class="subtab-count">${formatNumber(data.runs.length)}</span>
              </button>
            </div>
          </header>

          ${this.renderActivePane(data)}
        </section>
      </div>
    `;

    this.bindEvents(data);
  }

  private renderActivePane(data: HandbooksResponse): string {
    if (this.activeSection === 'summary') {
      return this.renderSummaryPane(data);
    }
    if (this.activeSection === 'notes') {
      return this.renderNotesPane(data);
    }
    if (this.activeSection === 'rollouts') {
      return this.renderRolloutsPane(data);
    }
    return this.renderAuditPane(data);
  }

  private renderSummaryPane(data: HandbooksResponse): string {
    const sum = data.memory_summary;
    const sumBytes = sum.bytes ?? new TextEncoder().encode(sum.content || '').length;
    const bytesOverLimit = sum.exists && sumBytes >= 10_000;
    const isOverBudget = sum.over_budget || bytesOverLimit;
    const sumRatio = pct(sum.est_tokens, sum.max_tokens);
    const sumTone = budgetTone(sum.est_tokens, sum.max_tokens, isOverBudget);

    const budgetBadge = bytesOverLimit
      ? `<span class="tag tag-crimson">${ICONS.warning}${sum.over_budget ? '超出 Token 与 10 KB 限制' : '超出 10 KB 限制'}</span>`
      : sum.over_budget
        ? `<span class="tag tag-crimson">${ICONS.warning}超出 Token 预算</span>`
        : '';

    return `
      <div class="handbook-pane">
        <div class="summary-meta-bar">
          <div class="summary-meta-top">
            <div class="summary-meta-badges">
              ${
                sum.exists
                  ? sum.valid_v1
                    ? `<span class="tag tag-jade">${ICONS.check}v1 结构校验通过</span>`
                    : `<span class="tag tag-brass">${ICONS.warning}四标题结构异常</span>`
                  : `<span class="tag tag-neutral">尚未建立</span>`
              }
              ${budgetBadge}
              <span class="tag tag-accent num" title="${escapeHtml(
                sum.last_usage ? `最近注入：${sum.last_usage}` : '尚未开场注入',
              )}">开场注入 ${formatNumber(sum.usage_count)} 次（${escapeHtml(
                formatRelativeTime(sum.last_usage),
              )}）</span>
            </div>
            ${
              sum.exists
                ? `<div class="segmented" role="group" aria-label="摘要阅读模式">
                    <button type="button" class="segmented-btn ${!this.summaryRaw ? 'active' : ''}" data-sum-mode="render">阅读</button>
                    <button type="button" class="segmented-btn ${this.summaryRaw ? 'active' : ''}" data-sum-mode="raw">源码</button>
                  </div>`
                : ''
            }
          </div>

          <div class="meter-item">
            <div class="meter-row">
              <span class="muted num">Token 预算：<strong>${formatNumber(sum.est_tokens)}</strong> / ${formatNumber(
                sum.max_tokens,
              )}（${sumRatio}%）</span>
              <span class="mono muted">${formatNumber(sum.chars)} / ${formatNumber(sum.max_chars)} 字符，${formatBytes(
                sumBytes,
              )} / 10 KB</span>
            </div>
            <div class="meter-track">
              <div class="meter-fill ${sumTone}" style="width: ${sumRatio}%"></div>
            </div>
          </div>
        </div>

        ${
          sum.exists
            ? this.summaryRaw
              ? `<pre class="doc-raw">${escapeHtml(sum.content)}</pre>`
              : `<article class="reading-sheet md-body">${renderMarkdown(sum.content)}</article>`
            : `<div class="empty-state">
                <div class="empty-title">当前作用域尚未生成 memory_summary.md</div>
                <div>完成一次记忆整理后，系统会在此生成只读开场手册并自动注入新对话。</div>
              </div>`
        }
      </div>
    `;
  }

  private renderNotesPane(data: HandbooksResponse): string {
    const notes = data.ad_hoc_notes ?? [];
    return `
      <div class="handbook-pane">
        <div class="notes-header">
          <span class="notes-desc">永久权威覆盖笔记（存储于 <span class="mono">extensions/ad_hoc/notes/</span>），每次 Phase 2 整理都会优先采纳，保存时自动脱敏。</span>
        </div>

        ${
          this.noteError
            ? `<div class="banner banner-danger note-banner">${ICONS.warning}<span>${escapeHtml(
                this.noteError,
              )}</span></div>`
            : ''
        }

        <div class="note-compose">
          <div class="form-inline">
            <input
              type="text"
              class="text-input mono input-med"
              data-note-slug
              placeholder="简短标识 slug（如 pref-lang）"
            />
            <button type="button" class="btn btn-primary" data-note-add>保存笔记</button>
          </div>
          <textarea
            class="textarea"
            data-note-content
            placeholder="输入需要长期生效的偏好、约束或事实修正…"
          ></textarea>
        </div>

        ${
          notes.length > 0
            ? `<div class="note-list">
                ${notes
                  .map(
                    (n) => `<article class="note-item">
                      <div class="note-head">
                        <div class="note-meta">
                          <span class="mono note-filename">${escapeHtml(n.filename)}</span>
                          <span>${escapeHtml(formatLocalTime(n.created_at))}</span>
                          <span>${escapeHtml(formatBytes(n.size_bytes))}</span>
                        </div>
                        <button type="button" class="btn btn-sm btn-ghost" data-note-delete="${escapeHtml(
                          n.filename,
                        )}">${ICONS.trash}删除</button>
                      </div>
                      <pre class="note-body">${escapeHtml(n.content.trim())}</pre>
                    </article>`,
                  )
                  .join('')}
              </div>`
            : `<div class="empty-state">
                <div class="empty-title">暂无 Ad-hoc 笔记</div>
                <div>在上方填写规则或偏好，即可在后续整理中作为最高优先级约束保留。</div>
              </div>`
        }
      </div>
    `;
  }

  private renderRolloutsPane(data: HandbooksResponse): string {
    if (data.rollouts.length === 0) {
      return `
        <div class="handbook-pane">
          <div class="empty-state">
            <div class="empty-title">暂无会话归档摘要</div>
            <div>Phase 1 提取完成后的会话会按时间归档在 <span class="mono">rollout_summaries/</span> 目录中。</div>
          </div>
        </div>
      `;
    }

    return `
      <div class="handbook-pane-flush">
        <div class="table-scroll">
          <table class="data-table">
            <thead>
              <tr>
                <th>归档文件与配对主题</th>
                <th class="col-num">创建时间</th>
                <th class="col-num">大小</th>
                <th class="col-num">读取次数</th>
                <th class="col-actions">操作</th>
              </tr>
            </thead>
            <tbody>
              ${data.rollouts
                .map(
                  (r) => `
                  <tr class="clickable-row" data-rollout-row="${escapeHtml(r.rel_path)}">
                    <td>
                      <div class="cell-title-wrap">
                        <span class="cell-title mono">${escapeHtml(r.filename)}</span>
                        ${
                          r.paired_engram_topic
                            ? `<span class="cell-sub mono" title="${escapeHtml(
                                r.paired_engram_topic,
                              )}">配对主题：${escapeHtml(r.paired_engram_topic)}</span>`
                            : `<span class="cell-sub">无配对 Engram 主题</span>`
                        }
                      </div>
                    </td>
                    <td class="cell-time col-num" title="${escapeHtml(r.created_at)}">${escapeHtml(
                      formatLocalTime(r.created_at),
                    )}</td>
                    <td class="mono muted col-num">${escapeHtml(formatBytes(r.size_bytes))}</td>
                    <td class="col-num">
                      <div class="usage-cell" title="${escapeHtml(
                        r.last_usage ? `最近读取：${r.last_usage}` : '尚未读取',
                      )}">
                        <span class="usage-count ${r.usage_count > 0 ? 'hot' : ''}">${formatNumber(
                          r.usage_count,
                        )}</span>
                        <span class="usage-recency">${escapeHtml(formatRelativeTime(r.last_usage))}</span>
                      </div>
                    </td>
                    <td class="col-actions">
                      <div class="row-actions">
                        <button type="button" class="btn btn-sm" data-rollout-preview="${escapeHtml(
                          r.rel_path,
                        )}">${ICONS.eye}阅读</button>
                        <button type="button" class="btn btn-sm btn-ghost" data-rollout-delete="${escapeHtml(
                          r.rel_path,
                        )}">${ICONS.trash}删除</button>
                      </div>
                    </td>
                  </tr>
                `,
                )
                .join('')}
            </tbody>
          </table>
        </div>
      </div>
    `;
  }

  private renderAuditPane(data: HandbooksResponse): string {
    const baselineBar = `
      <div class="baseline-bar">
        <div class="baseline-info">
          <span class="inline-icon">${ICONS.git}</span>
          <span>单提交基线</span>
          ${
            data.baseline
              ? `<span class="tag tag-jade mono" title="${escapeHtml(data.baseline.message)}">${escapeHtml(
                  data.baseline.short_sha,
                )}</span>
                 <span class="muted">${escapeHtml(formatLocalTime(data.baseline.date))}</span>`
              : `<span class="tag tag-neutral">暂无基线</span>`
          }
          ${
            data.baseline && data.baseline.dirty_files_count > 0
              ? `<span class="tag tag-brass">待清理变更 ${formatNumber(data.baseline.dirty_files_count)} 项</span>`
              : ''
          }
        </div>
        <span class="muted">成功整理后自动重置为单 commit，防止已删隐私滞留历史</span>
      </div>
    `;

    if (data.runs.length === 0) {
      return `
        <div class="handbook-pane-flush">
          ${baselineBar}
          <div class="empty-state">
            <div class="empty-title">暂无整理运行记录</div>
            <div>执行首次后台整理或 /consolidate-memory 后，每次运行的统计与耗时将记录于此。</div>
          </div>
        </div>
      `;
    }

    return `
      <div class="handbook-pane-flush">
        ${baselineBar}
        <div class="table-scroll">
          <table class="data-table">
            <thead>
              <tr>
                <th>运行编号与仓库</th>
                <th>状态</th>
                <th class="col-num">完成时间与耗时</th>
                <th class="col-num">提取 / 跳过 / 失败</th>
                <th>结果详情</th>
              </tr>
            </thead>
            <tbody>
              ${data.runs.map((r) => this.renderRunRow(r)).join('')}
            </tbody>
          </table>
        </div>
      </div>
    `;
  }

  private renderRunRow(r: ConsolidationRunItem): string {
    const statusBadge =
      r.status === 'finished'
        ? `<span class="tag tag-jade">成功</span>`
        : r.status === 'failed'
          ? `<span class="tag tag-crimson">失败</span>`
          : `<span class="tag tag-accent">${escapeHtml(r.status)}</span>`;
    const durationText =
      r.duration_ms !== null && r.duration_ms >= 0
        ? r.duration_ms >= 1000
          ? `${(r.duration_ms / 1000).toFixed(1)}s`
          : `${r.duration_ms}ms`
        : '—';
    const countsText =
      r.extracted_count !== null || r.noop_count !== null || r.failed_count !== null
        ? `${r.extracted_count ?? 0} / ${r.noop_count ?? 0} / ${r.failed_count ?? 0}`
        : `共 ${r.sessions_processed} 会话`;
    const detailText = r.error_message
      ? `<span class="text-danger" title="${escapeHtml(r.error_message)}">${escapeHtml(
          r.error_message.slice(0, 120),
        )}</span>`
      : r.commit_sha
        ? `<span class="mono muted">基线 ${escapeHtml(r.commit_sha.slice(0, 7))}，Engram +${r.engram_synced}</span>`
        : `<span class="muted num">Engram +${r.engram_synced}</span>`;
    const ts = r.finished_at || r.started_at || '';
    return `
      <tr>
        <td>
          <div class="cell-title-wrap">
            <span class="cell-title mono">${escapeHtml(r.run_id)}</span>
            <span class="cell-sub mono">${escapeHtml(r.repo_id || 'global')}</span>
          </div>
        </td>
        <td>${statusBadge}</td>
        <td class="cell-time col-num" title="${escapeHtml(ts)}">
          ${escapeHtml(formatLocalTime(ts))}
          <span class="cell-time-sub">耗时 ${escapeHtml(durationText)}</span>
        </td>
        <td class="mono col-num">${escapeHtml(countsText)}</td>
        <td>${detailText}</td>
      </tr>
    `;
  }

  private bindEvents(data: HandbooksResponse): void {
    if (!this.container) return;

    this.container.querySelectorAll<HTMLButtonElement>('[data-hb-scope]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const scope = btn.dataset.hbScope;
        if (scope && scope !== data.selected_scope) {
          this.callbacks.onSelectScope(scope);
        }
      });
    });

    this.container.querySelectorAll<HTMLButtonElement>('[data-hb-section]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const sec = btn.dataset.hbSection as HandbookSection | undefined;
        if (sec && sec !== this.activeSection) {
          this.activeSection = sec;
          this.noteError = null;
          if (this.lastVm) this.update(this.lastVm);
        }
      });
    });

    this.container.querySelector('[data-hb-reset-scope]')?.addEventListener('click', () => {
      this.callbacks.onResetScope(data.selected_scope);
    });

    this.container.querySelectorAll<HTMLButtonElement>('[data-sum-mode]').forEach((btn) => {
      btn.addEventListener('click', () => {
        this.summaryRaw = btn.dataset.sumMode === 'raw';
        if (this.lastVm) this.update(this.lastVm);
      });
    });

    this.container.querySelector<HTMLButtonElement>('[data-note-add]')?.addEventListener('click', async (e) => {
      const btn = e.currentTarget as HTMLButtonElement;
      const slug = this.container?.querySelector<HTMLInputElement>('[data-note-slug]')?.value.trim() || 'note';
      const content = this.container?.querySelector<HTMLTextAreaElement>('[data-note-content]')?.value ?? '';
      if (!content.trim()) {
        this.noteError = '笔记内容不能为空，请输入偏好或约束说明。';
        if (this.lastVm) this.update(this.lastVm);
        return;
      }
      btn.disabled = true;
      this.noteError = null;
      try {
        await this.callbacks.onAddNote(slug, content);
      } catch (err) {
        this.noteError = err instanceof Error ? err.message : String(err);
        if (this.lastVm) this.update(this.lastVm);
      }
    });

    this.container.querySelectorAll<HTMLButtonElement>('[data-note-delete]').forEach((btn) => {
      btn.addEventListener('click', async () => {
        const fn = btn.dataset.noteDelete;
        if (!fn) return;
        btn.disabled = true;
        this.noteError = null;
        try {
          await this.callbacks.onDeleteNote(fn);
        } catch (err) {
          this.noteError = err instanceof Error ? err.message : String(err);
          if (this.lastVm) this.update(this.lastVm);
        }
      });
    });

    const rolloutMap = new Map(data.rollouts.map((r) => [r.rel_path, r]));

    this.container.querySelectorAll<HTMLTableRowElement>('[data-rollout-row]').forEach((tr) => {
      tr.addEventListener('click', () => {
        const relPath = tr.dataset.rolloutRow;
        if (relPath) this.callbacks.onPreviewRollout(relPath);
      });
    });

    this.container.querySelectorAll<HTMLButtonElement>('[data-rollout-preview]').forEach((btn) => {
      btn.addEventListener('click', (e) => {
        e.stopPropagation();
        const relPath = btn.dataset.rolloutPreview;
        if (relPath) this.callbacks.onPreviewRollout(relPath);
      });
    });

    this.container.querySelectorAll<HTMLButtonElement>('[data-rollout-delete]').forEach((btn) => {
      btn.addEventListener('click', (e) => {
        e.stopPropagation();
        const item = rolloutMap.get(btn.dataset.rolloutDelete || '');
        if (item) this.callbacks.onDeleteRollout(item);
      });
    });
  }
}
