// Minimal element builder. Text goes through textContent and attributes through
// properties, never innerHTML: tab titles from other devices are untrusted.
type Child = Node | string | null | undefined | false;
type Props<K extends keyof HTMLElementTagNameMap> = Partial<Omit<HTMLElementTagNameMap[K], 'style'>> & {
  className?: string;
};

export function h<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  props: Props<K> = {},
  ...children: Child[]
): HTMLElementTagNameMap[K] {
  const el = Object.assign(document.createElement(tag), props);
  for (const child of children) {
    if (child) el.append(child);
  }
  return el;
}

/** The extension's name with its icon on the left. */
export function brandTitle(): HTMLHeadingElement {
  // The 32px file is shown at 20px so it stays sharp on high-density screens.
  const icon = h('img', { src: '/icon/32.png', alt: '', width: 20, height: 20 });
  return h('h1', { className: 'brand' }, icon, 'Universal Browser Sync');
}

export function render(root: HTMLElement, ...children: Child[]): void {
  root.replaceChildren(...children.filter((c): c is Node | string => !!c));
}

export function timeAgo(ms: number): string {
  const s = Math.round((Date.now() - ms) / 1000);
  if (s < 60) return 'just now';
  if (s < 3600) return `${Math.floor(s / 60)} min ago`;
  if (s < 86400) return `${Math.floor(s / 3600)} h ago`;
  return `${Math.floor(s / 86400)} d ago`;
}

/** Disables a form's controls while `fn` runs and shows its error, if any, in `errorEl`. */
export async function busy(form: HTMLElement, errorEl: HTMLElement, fn: () => Promise<void>): Promise<void> {
  const controls = [...form.querySelectorAll<HTMLInputElement | HTMLButtonElement>('input, button')];
  controls.forEach((c) => (c.disabled = true));
  errorEl.textContent = '';
  try {
    await fn();
  } catch (err) {
    errorEl.textContent = err instanceof Error ? err.message : String(err);
  } finally {
    controls.forEach((c) => (c.disabled = false));
  }
}
