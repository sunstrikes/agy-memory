import type { ExternalSessionPreview, MemoryDetail, RolloutDetail } from '../types';
import {
  escapeHtml,
  formatBytes,
  formatLocalTime,
  formatNumber,
  formatRelativeTime,
  ICONS,
  renderMarkdown,
  typeLabel,
  typeToneClass,
} from '../utils';

export type DrawerState =
  | { kind: 'closed' }
  | { kind: 'loading'; title: string }
  | { kind: 'error'; title: string; message: string }
  | { kind: 'memory'; detail: MemoryDetail; rawMode: boolean }
  | { kind: 'rollout'; detail: RolloutDetail; rawMode: boolean }
  | { kind: 'external_session'; detail: ExternalSessionPreview };

export interface DrawerCallbacks {
  onTogglePin: (detail: MemoryDetail) => void;
  onSoftDeleteMemory: (detail: MemoryDetail) => void;
  onRestoreMemory: (detail: MemoryDetail) => void;
  onHardDeleteMemory: (detail: MemoryDetail) => void;
  onForgetMemory: (detail: MemoryDetail) => void;
  onOpenPairedRollout: (relPath: string) => void;
  onDeleteRollout: (detail: RolloutDetail) => void;
  onImportExternalSession?: (detail: ExternalSessionPreview) => void;
}

export class DrawerView {
  private host: HTMLElement | null = null;
  private state: DrawerState = { kind: 'closed' };
  private callbacks: DrawerCallbacks;

  constructor(callbacks: DrawerCallbacks) {
    this.callbacks = callbacks;
    window.addEventListener('keydown', (e) => {
      if (e.key === 'Escape' && this.state.kind !== 'closed') {
        if (document.querySelector('.modal-backdrop')) return;
        this.close();
      }
    });
  }

  mount(host: HTMLElement): void {
    this.host = host;
  }

  getState(): DrawerState {
    return this.state;
  }

  setLoading(title: string): void {
    this.state = { kind: 'loading', title };
    this.render();
  }

  setError(title: string, message: string): void {
    this.state = { kind: 'error', title, message };
    this.render();
  }

  openMemory(detail: MemoryDetail): void {
    const rawMode = this.state.kind === 'memory' ? this.state.rawMode : false;
    this.state = { kind: 'memory', detail, rawMode };
    this.render();
  }

  openRollout(detail: RolloutDetail): void {
    const rawMode = this.state.kind === 'rollout' ? this.state.rawMode : false;
    this.state = { kind: 'rollout', detail, rawMode };
    this.render();
  }

  openExternalSession(detail: ExternalSessionPreview): void {
    this.state = { kind: 'external_session', detail };
    this.render();
  }

  close(): void {
    this.state = { kind: 'closed' };
    this.render();
  }

  private render(): void {
    if (!this.host) return;
    if (this.state.kind === 'closed') {
      this.host.innerHTML = '';
      return;
    }

    if (this.state.kind === 'loading') {
      this.host.innerHTML = this.wrapDrawer(
        escapeHtml(this.state.title),
        `<div class="empty-state"><div class="empty-title">正在加载详情…</div></div>`,
        '',
      );
      this.bindShellEvents();
      return;
    }

    if (this.state.kind === 'error') {
      this.host.innerHTML = this.wrapDrawer(
        escapeHtml(this.state.title),
        `<div class="banner banner-danger">${ICONS.warning}<span>${escapeHtml(this.state.message)}</span></div>`,
        '',
      );
      this.bindShellEvents();
      return;
    }

    if (this.state.kind === 'memory') {
      const d = this.state.detail;
      const isDeleted = Boolean(d.deleted_at);
      const rawMode = this.state.rawMode;

      const badges = [
        `<span class="tag tag-neutral">${escapeHtml(d.project || 'global')}</span>`,
        `<span class="tag ${typeToneClass(d.mem_type)}">${escapeHtml(typeLabel(d.mem_type))}</span>`,
        d.scope ? `<span class="tag tag-neutral">${escapeHtml(d.scope)}</span>` : '',
        d.is_important ? `<span class="tag tag-accent">重要</span>` : '',
        d.pinned ? `<span class="tag tag-brass">已置顶</span>` : '',
        isDeleted ? `<span class="tag tag-crimson">回收站</span>` : '',
      ]
        .filter(Boolean)
        .join('');

      const bodyHtml = `
        <div class="cell-tags">${badges}</div>
        <div class="meta-grid">
          <div class="meta-item">
            <span class="meta-key">记忆编号</span>
            <span class="meta-val mono">#${d.id}</span>
          </div>
          <div class="meta-item">
            <span class="meta-key">主题键 (topic_key)</span>
            <span class="meta-val mono" title="${escapeHtml(d.topic_key || '—')}">${escapeHtml(d.topic_key || '—')}</span>
          </div>
          <div class="meta-item">
            <span class="meta-key">存入时间</span>
            <span class="meta-val" title="${escapeHtml(d.created_at)}">${escapeHtml(formatLocalTime(d.created_at, true))}</span>
          </div>
          <div class="meta-item">
            <span class="meta-key">更新时间</span>
            <span class="meta-val" title="${escapeHtml(d.updated_at)}">${escapeHtml(formatLocalTime(d.updated_at, true))}</span>
          </div>
          <div class="meta-item">
            <span class="meta-key">精确召回</span>
            <span class="meta-val">${formatNumber(d.usage_count)} 次（${escapeHtml(
              d.last_usage ? formatRelativeTime(d.last_usage) : '从未召回',
            )}）</span>
          </div>
          <div class="meta-item">
            <span class="meta-key">修订与去重</span>
            <span class="meta-val">第 ${formatNumber(d.revision_count)} 版，去重 ${formatNumber(d.duplicate_count)} 次</span>
          </div>
          ${
            d.deleted_at
              ? `<div class="meta-item meta-item-full">
                  <span class="meta-key">软删除时间</span>
                  <span class="meta-val" title="${escapeHtml(d.deleted_at)}">${escapeHtml(
                    formatLocalTime(d.deleted_at, true),
                  )}</span>
                </div>`
              : ''
          }
          ${
            d.paired_rollout_rel_path
              ? `<div class="meta-item meta-item-full">
                  <span class="meta-key">关联会话归档</span>
                  <div class="form-inline">
                    <span class="mono meta-val-wrap">${escapeHtml(d.paired_rollout_rel_path)}</span>
                    <button class="btn btn-sm" type="button" data-open-paired-rollout>${ICONS.file}查看归档</button>
                  </div>
                </div>`
              : ''
          }
        </div>
        <div class="drawer-section-head">
          <span class="muted">记忆正文</span>
          <div class="segmented" role="group" aria-label="正文视图模式">
            <button type="button" class="segmented-btn ${!rawMode ? 'active' : ''}" data-drawer-mode="render">阅读</button>
            <button type="button" class="segmented-btn ${rawMode ? 'active' : ''}" data-drawer-mode="raw">源码</button>
          </div>
        </div>
        <div class="drawer-content-sheet">
          ${
            rawMode
              ? `<pre class="doc-raw">${escapeHtml(d.content)}</pre>`
              : `<div class="md-body">${renderMarkdown(d.content)}</div>`
          }
        </div>
      `;

      const footerHtml = isDeleted
        ? `
          <div class="row-actions">
            <button class="btn" type="button" data-drawer-pin>${d.pinned ? ICONS.pinFilled : ICONS.pin}${
              d.pinned ? '取消置顶' : '置顶'
            }</button>
          </div>
          <div class="row-actions">
            <button class="btn btn-primary" type="button" data-drawer-restore>${ICONS.restore}恢复记忆</button>
            <button class="btn btn-danger" type="button" data-drawer-hard-delete>${ICONS.trash}永久清空</button>
          </div>
        `
        : `
          <div class="row-actions">
            <button class="btn" type="button" data-drawer-pin>${d.pinned ? ICONS.pinFilled : ICONS.pin}${
              d.pinned ? '取消置顶' : '置顶记忆'
            }</button>
          </div>
          <div class="row-actions">
            <button class="btn btn-warning" type="button" data-drawer-forget>彻底遗忘</button>
            <button class="btn btn-danger" type="button" data-drawer-soft-delete>${ICONS.trash}移入回收站</button>
          </div>
        `;

      this.host.innerHTML = this.wrapDrawer(escapeHtml(d.title || `记忆 #${d.id}`), bodyHtml, footerHtml);
      this.bindShellEvents();

      this.host.querySelector('[data-drawer-pin]')?.addEventListener('click', () => {
        this.callbacks.onTogglePin(d);
      });
      this.host.querySelector('[data-drawer-forget]')?.addEventListener('click', () => {
        this.callbacks.onForgetMemory(d);
      });
      this.host.querySelector('[data-drawer-soft-delete]')?.addEventListener('click', () => {
        this.callbacks.onSoftDeleteMemory(d);
      });
      this.host.querySelector('[data-drawer-restore]')?.addEventListener('click', () => {
        this.callbacks.onRestoreMemory(d);
      });
      this.host.querySelector('[data-drawer-hard-delete]')?.addEventListener('click', () => {
        this.callbacks.onHardDeleteMemory(d);
      });
      this.bindModeToggle();
      this.host.querySelector('[data-open-paired-rollout]')?.addEventListener('click', () => {
        if (d.paired_rollout_rel_path) {
          this.callbacks.onOpenPairedRollout(d.paired_rollout_rel_path);
        }
      });
      return;
    }

    if (this.state.kind === 'external_session') {
      const p = this.state.detail;
      const turnsHtml =
        p.turns.length === 0
          ? '<p class="muted">（未解析到可展示的用户/助手轮次）</p>'
          : p.turns
              .map(
                (t) => `
                  <div class="import-preview-turn ${t.role === 'user' ? 'is-user' : 'is-assistant'}">
                    <div class="import-preview-turn-head">
                      <span class="tag ${t.role === 'user' ? 'tag-accent' : 'tag-neutral'}">${
                        t.role === 'user' ? '用户' : '助手'
                      }</span>
                      <span class="muted mono">${escapeHtml(
                        t.created_at ? formatLocalTime(t.created_at, true) : '',
                      )}</span>
                    </div>
                    <div class="import-preview-turn-body">${escapeHtml(t.text)}</div>
                  </div>
                `,
              )
              .join('');

      const bodyHtml = `
        <div class="cell-tags">
          <span class="tag tag-accent">${escapeHtml(p.source_label)}</span>
          <span class="tag tag-neutral">${escapeHtml(p.repo_id || 'global')}</span>
          ${p.git_branch ? `<span class="tag tag-jade mono">${escapeHtml(p.git_branch)}</span>` : ''}
        </div>
        <div class="meta-grid">
          <div class="meta-item meta-item-full">
            <span class="meta-key">会话 ID</span>
            <span class="meta-val mono">${escapeHtml(p.conversation_id)}</span>
          </div>
          <div class="meta-item meta-item-full">
            <span class="meta-key">工作目录 (cwd)</span>
            <span class="meta-val mono meta-val-wrap">${escapeHtml(p.cwd || '（无匹配，归入 global）')}</span>
          </div>
          <div class="meta-item meta-item-full">
            <span class="meta-key">源文件路径（只读）</span>
            <span class="meta-val mono meta-val-wrap">${escapeHtml(p.source_path)}</span>
          </div>
          <div class="meta-item">
            <span class="meta-key">对话轮次 / 条目</span>
            <span class="meta-val">${formatNumber(p.user_turns)} 轮提问 / ${formatNumber(p.total_entries)} 条记录</span>
          </div>
          <div class="meta-item">
            <span class="meta-key">文件大小</span>
            <span class="meta-val">${escapeHtml(formatBytes(p.size_bytes))}</span>
          </div>
          <div class="meta-item">
            <span class="meta-key">起始时间</span>
            <span class="meta-val">${escapeHtml(formatLocalTime(p.first_ts, true))}</span>
          </div>
          <div class="meta-item">
            <span class="meta-key">最后时间</span>
            <span class="meta-val">${escapeHtml(formatLocalTime(p.last_ts, true))}</span>
          </div>
        </div>
        <div class="drawer-section-head">
          <span class="muted">最近对话摘录（已脱敏，只读预览）</span>
        </div>
        <div class="import-preview-turns">${turnsHtml}</div>
      `;

      const footerHtml = `
        <span class="muted">导入会走 Phase 1/2 蒸馏，不会修改外部源文件</span>
        <button class="btn btn-primary" type="button" data-drawer-import-ext>${ICONS.importIcon}立即导入此会话</button>
      `;
      this.host.innerHTML = this.wrapDrawer(
        escapeHtml(p.title || p.conversation_id),
        bodyHtml,
        footerHtml,
      );
      this.bindShellEvents();
      this.host.querySelector('[data-drawer-import-ext]')?.addEventListener('click', () => {
        this.callbacks.onImportExternalSession?.(p);
      });
      return;
    }

    // Rollout detail
    const r = this.state.detail;
    const rawMode = this.state.rawMode;
    const bodyHtml = `
      <div class="meta-grid">
        <div class="meta-item meta-item-full">
          <span class="meta-key">归档路径</span>
          <span class="meta-val mono" title="${escapeHtml(r.rel_path)}">${escapeHtml(r.rel_path)}</span>
        </div>
        <div class="meta-item">
          <span class="meta-key">创建时间</span>
          <span class="meta-val" title="${escapeHtml(r.created_at)}">${escapeHtml(formatLocalTime(r.created_at, true))}</span>
        </div>
        <div class="meta-item">
          <span class="meta-key">文件大小</span>
          <span class="meta-val">${escapeHtml(formatBytes(r.size_bytes))}</span>
        </div>
        <div class="meta-item">
          <span class="meta-key">读取次数</span>
          <span class="meta-val">${formatNumber(r.usage_count)} 次（${escapeHtml(
            r.last_usage ? formatRelativeTime(r.last_usage) : '从未读取',
          )}）</span>
        </div>
        <div class="meta-item">
          <span class="meta-key">配对 Engram 主题</span>
          <span class="meta-val mono" title="${escapeHtml(r.paired_engram_topic || '无')}">${escapeHtml(
            r.paired_engram_topic || '无',
          )}</span>
        </div>
      </div>
      <div class="drawer-section-head">
        <span class="muted">归档摘要正文</span>
        <div class="segmented" role="group" aria-label="归档视图模式">
          <button type="button" class="segmented-btn ${!rawMode ? 'active' : ''}" data-drawer-mode="render">阅读</button>
          <button type="button" class="segmented-btn ${rawMode ? 'active' : ''}" data-drawer-mode="raw">源码</button>
        </div>
      </div>
      <div class="drawer-content-sheet">
        ${
          rawMode
            ? `<pre class="doc-raw">${escapeHtml(r.content)}</pre>`
            : `<div class="md-body">${renderMarkdown(r.content)}</div>`
        }
      </div>
    `;
    const footerHtml = `
      <span class="muted">删除后下次整理将自动清理手册中的关联引用</span>
      <button class="btn btn-danger" type="button" data-drawer-delete-rollout>${ICONS.trash}删除归档</button>
    `;
    this.host.innerHTML = this.wrapDrawer(escapeHtml(r.filename), bodyHtml, footerHtml);
    this.bindShellEvents();
    this.bindModeToggle();
    this.host.querySelector('[data-drawer-delete-rollout]')?.addEventListener('click', () => {
      this.callbacks.onDeleteRollout(r);
    });
  }

  private wrapDrawer(titleHtml: string, bodyHtml: string, footerHtml: string): string {
    return `
      <div class="overlay-backdrop" data-drawer-backdrop>
        <aside class="drawer" role="dialog" aria-modal="true">
          <div class="drawer-header">
            <h2 class="drawer-title">${titleHtml}</h2>
            <button class="btn-icon" type="button" data-drawer-close aria-label="关闭抽屉">${ICONS.close}</button>
          </div>
          <div class="drawer-body">${bodyHtml}</div>
          ${footerHtml ? `<div class="drawer-footer">${footerHtml}</div>` : ''}
        </aside>
      </div>
    `;
  }

  private bindShellEvents(): void {
    const backdrop = this.host?.querySelector<HTMLElement>('[data-drawer-backdrop]');
    backdrop?.addEventListener('click', (e) => {
      if (e.target === backdrop) this.close();
    });
    this.host?.querySelector('[data-drawer-close]')?.addEventListener('click', () => {
      this.close();
    });
  }

  private bindModeToggle(): void {
    this.host?.querySelectorAll<HTMLButtonElement>('[data-drawer-mode]').forEach((btn) => {
      btn.addEventListener('click', () => {
        const mode = btn.dataset.drawerMode === 'raw';
        if (this.state.kind === 'memory' || this.state.kind === 'rollout') {
          this.state = { ...this.state, rawMode: mode };
          this.render();
        }
      });
    });
  }
}
