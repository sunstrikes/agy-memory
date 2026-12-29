import { escapeHtml, ICONS } from '../utils';

export type ToastKind = 'success' | 'error' | 'warning' | 'info';

export interface ToastItem {
  id: number;
  kind: ToastKind;
  message: string;
}

export class ToastManager {
  private items: ToastItem[] = [];
  private nextId = 1;
  private container: HTMLElement | null = null;

  mount(container: HTMLElement): void {
    this.container = container;
    this.render();
  }

  show(message: string, kind: ToastKind = 'info', durationMs = 3600): void {
    const id = this.nextId++;
    this.items.push({ id, kind, message });
    if (this.items.length > 4) {
      this.items.shift();
    }
    this.render();
    if (durationMs > 0) {
      window.setTimeout(() => this.dismiss(id), durationMs);
    }
  }

  dismiss(id: number): void {
    const before = this.items.length;
    this.items = this.items.filter((t) => t.id !== id);
    if (this.items.length !== before) {
      this.render();
    }
  }

  private render(): void {
    if (!this.container) return;
    if (this.items.length === 0) {
      this.container.innerHTML = '';
      return;
    }
    this.container.innerHTML = this.items
      .map(
        (t) => `
      <div class="toast toast-${t.kind}" role="status">
        <div class="toast-msg">${escapeHtml(t.message)}</div>
        <button class="btn-icon" type="button" data-toast-close="${t.id}" aria-label="关闭通知">${ICONS.close}</button>
      </div>`,
      )
      .join('');
    this.container.querySelectorAll<HTMLButtonElement>('[data-toast-close]').forEach((btn) => {
      btn.addEventListener('click', () => {
        this.dismiss(Number(btn.dataset.toastClose));
      });
    });
  }
}
