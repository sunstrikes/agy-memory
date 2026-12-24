import type { MemoryDetail, RolloutDetail } from '../types';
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
  | { kind: 'memory'; detail: MemoryDetail; rawMode: boolean; editing: boolean }
  | { kind: 'rollout'; detail: RolloutDetail; rawMode: boolean };

export interface DrawerCallbacks {
  onTogglePin: (detail: MemoryDetail) => void;
  onUpdateMemory: (detail: MemoryDetail, patch: { title: string; mem_type: string; content: string }) => Promise<void>;
  onSoftDeleteMemory: (detail: MemoryDetail) => void;
  onRestoreMemory: (detail: MemoryDetail) => void;
  onHardDeleteMemory: (detail: MemoryDetail) => void;
  onForgetMemory: (detail: MemoryDetail) => void;
  onOpenPairedRollout: (relPath: string) => void;
  onDeleteRollout: (detail: RolloutDetail) => void;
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
    this.state = { kind: 'memory', detail, rawMode, editing: false };
    this.render();
  }

  openRollout(detail: RolloutDetail): void {
    const rawMode = this.state.kind === 'rollout' ? this.state.rawMode : false;
    this.state = { kind: 'rollout', detail, rawMode };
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
      const editing = this.state.editing;

      const badges = [
        `<span class="badge badge-neutral">${escapeHtml(d.project || 'global')}</span>`,
        `<span class="badge ${typeToneClass(d.mem_type)}">${escapeHtml(typeLabel(d.mem_type))}</span>`,
        d.scope ? `<span class="badge badge-neutral">${escapeHtml(d.scope)}</span>` : '',
        d.is_important ? `<span class="badge badge-info">重要</span>` : '',
        d.pinned ? `<span class="badge badge-warning">已置顶</span>` : '',
        isDeleted ? `<span class="badge badge-danger">回收站</span>` : '',
      ]
        .filter(Boolean)
        .join('');

      const editHtml = `
        <div class="field-stack">
          <label class="field-label" for="dw-title">标题</label>
          <input id="dw-title" type="text" class="text-input" data-edit-title value="${escapeHtml(d.title)}" />
        </div>
        <div class="field-stack">
          <label class="field-label" for="dw-type">类型</label>
          <input id="dw-type" type="text" class="text-input mono" data-edit-type value="${escapeHtml(d.mem_type)}" />
        </div>
        <div class="field-stack">
          <label class="field-label" for="dw-content">正文</label>
          <textarea id="dw-content" class="textarea doc-editor" data-edit-content>${escapeHtml(d.content)}</textarea>
        </div>
        ${
          d.topic_key
            ? `<div class="muted" style="font-size:11.5px;">该条目含 topic_key（<span class="mono">${escapeHtml(
                d.topic_key,
              )}</span>），保存将通过 <span class="mono">engram save</span> 原地更新。</div>`
            : ''
        }
        <div data-edit-err></div>
      `;

      const bodyHtml = `
        <div class="cell-badges">${badges}</div>
        <div class="meta-grid">
          <div class="meta-item">
            <span class="meta-key">记忆 ID</span>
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
            <span class="meta-key">单条精确召回</span>
            <span class="meta-val">${formatNumber(d.usage_count)} 次 · ${escapeHtml(
              d.last_usage ? formatRelativeTime(d.last_usage) : '从未召回',
            )}</span>
          </div>
          <div class="meta-item">
            <span class="meta-key">修订 / 去重</span>
            <span class="meta-val">第 ${formatNumber(d.revision_count)} 版 · 去重 ${formatNumber(d.duplicate_count)} 次</span>
          </div>
          ${
            d.deleted_at
              ? `<div class="meta-item" style="grid-column: 1 / -1">
                  <span class="meta-key">软删除时间</span>
                  <span class="meta-val" title="${escapeHtml(d.deleted_at)}">${escapeHtml(
                    formatLocalTime(d.deleted_at, true),
                  )}</span>
                </div>`
              : ''
          }
          ${
            d.paired_rollout_rel_path
              ? `<div class="meta-item" style="grid-column: 1 / -1">
                  <span class="meta-key">关联会话归档 (rollout_summary)</span>
                  <div class="form-inline" style="margin-top: 2px;">
                    <span class="mono" style="word-break: break-all;">${escapeHtml(d.paired_rollout_rel_path)}</span>
                    <button class="btn btn-sm" type="button" data-open-paired-rollout>${ICONS.file}预览原文</button>
                  </div>
                </div>`
              : ''
          }
        </div>
        ${
          editing
            ? editHtml
            : `
              <div class="doc-card-tools" style="justify-content: space-between;">
                <span class="muted" style="font-size: 12px;">记忆正文</span>
                <div class="segmented">
                  <button type="button" class="segmented-btn ${!rawMode ? 'active' : ''}" data-drawer-mode="render">渲染</button>
                  <button type="button" class="segmented-btn ${rawMode ? 'active' : ''}" data-drawer-mode="raw">源码</button>
                </div>
              </div>
              <div class="drawer-content-box">
                ${
                  rawMode
                    ? `<pre class="doc-raw">${escapeHtml(d.content)}</pre>`
                    : `<div class="md-body">${renderMarkdown(d.content)}</div>`
                }
              </div>
            `
        }
      `;

      const footerHtml = editing
        ? `
          <span class="muted" style="font-size:12px;">密钥将被自动脱敏</span>
          <div class="row-actions">
            <button class="btn" type="button" data-edit-cancel>取消</button>
            <button class="btn btn-primary" type="button" data-edit-save>保存修改</button>
          </div>
        `
        : isDeleted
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
              <button class="btn" type="button" data-drawer-edit>编辑</button>
            </div>
            <div class="row-actions">
              <button class="btn btn-warning" type="button" data-drawer-forget>彻底遗忘</button>
              <button class="btn btn-danger" type="button" data-drawer-soft-delete>${ICONS.trash}移入回收站</button>
            </div>
          `;

      this.host.innerHTML = this.wrapDrawer(escapeHtml(d.title || `记忆 #${d.id}`), bodyHtml, footerHtml);
      this.bindShellEvents();

      if (editing) {
        this.host.querySelector('[data-edit-cancel]')?.addEventListener('click', () => {
          this.state = { kind: 'memory', detail: d, rawMode, editing: false };
          this.render();
        });
        this.host.querySelector<HTMLButtonElement>('[data-edit-save]')?.addEventListener('click', async (e) => {
          const btn = e.currentTarget as HTMLButtonElement;
          const title = this.host?.querySelector<HTMLInputElement>('[data-edit-title]')?.value.trim() ?? '';
          const mem_type = this.host?.querySelector<HTMLInputElement>('[data-edit-type]')?.value.trim() ?? 'manual';
          const content = this.host?.querySelector<HTMLTextAreaElement>('[data-edit-content]')?.value ?? '';
          const errEl = this.host?.querySelector<HTMLElement>('[data-edit-err]');
          if (!title || !content.trim()) {
            if (errEl) errEl.innerHTML = `<div class="banner banner-danger" style="margin:0;">标题和正文不能为空</div>`;
            return;
          }
          btn.disabled = true;
          try {
            await this.callbacks.onUpdateMemory(d, { title, mem_type, content });
          } catch (err) {
            btn.disabled = false;
            const msg = err instanceof Error ? err.message : String(err);
            if (errEl) errEl.innerHTML = `<div class="banner banner-danger" style="margin:0;">${escapeHtml(msg)}</div>`;
          }
        });
      } else {
        this.host.querySelector('[data-drawer-pin]')?.addEventListener('click', () => {
          this.callbacks.onTogglePin(d);
        });
        this.host.querySelector('[data-drawer-edit]')?.addEventListener('click', () => {
          this.state = { kind: 'memory', detail: d, rawMode, editing: true };
          this.render();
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
      }
      this.host.querySelector('[data-open-paired-rollout]')?.addEventListener('click', () => {
        if (d.paired_rollout_rel_path) {
          this.callbacks.onOpenPairedRollout(d.paired_rollout_rel_path);
        }
      });
      return;
    }

    // Rollout detail
    const r = this.state.detail;
    const rawMode = this.state.rawMode;
    const bodyHtml = `
      <div class="meta-grid">
        <div class="meta-item" style="grid-column: 1 / -1">
          <span class="meta-key">相对路径</span>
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
          <span class="meta-val">${formatNumber(r.usage_count)} 次 · ${escapeHtml(
            r.last_usage ? formatRelativeTime(r.last_usage) : '从未读取',
          )}</span>
        </div>
        <div class="meta-item">
          <span class="meta-key">配对 Engram 主题</span>
          <span class="meta-val mono" title="${escapeHtml(r.paired_engram_topic || '无')}">${escapeHtml(
            r.paired_engram_topic || '无',
          )}</span>
        </div>
      </div>
      <div class="doc-card-tools" style="justify-content: space-between;">
        <span class="muted" style="font-size: 12px;">归档摘要正文</span>
        <div class="segmented">
          <button type="button" class="segmented-btn ${!rawMode ? 'active' : ''}" data-drawer-mode="render">渲染</button>
          <button type="button" class="segmented-btn ${rawMode ? 'active' : ''}" data-drawer-mode="raw">源码</button>
        </div>
      </div>
      <div class="drawer-content-box">
        ${
          rawMode
            ? `<pre class="doc-raw">${escapeHtml(r.content)}</pre>`
            : `<div class="md-body">${renderMarkdown(r.content)}</div>`
        }
      </div>
    `;
    const footerHtml = `
      <span class="muted" style="font-size: 12px;">删除后下次整理将自动清理手册中的关联引用</span>
      <button class="btn btn-danger" type="button" data-drawer-delete-rollout>${ICONS.trash}删除此归档</button>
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
