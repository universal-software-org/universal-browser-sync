// View-only Open tabs | History | Bookmarks tabs, shared by the popup and the settings page.
//
// Open tabs are the other devices' snapshots that tabs sync keeps. History and bookmarks are the
// account's copy, fetched on demand into the background's memory (see background/browse.ts).
import { browser } from 'wxt/browser';

import type { BookmarkView, HistoryItemView } from '@/background/browse';
import { isSyncableUrl } from '@/collections/tabs';
import { h, render, timeAgo } from '@/lib/dom';
import { send } from '@/lib/messages';

export type DataView = 'tabs' | 'history' | 'bookmarks';
const DATA_LABELS: Record<DataView, string> = { tabs: 'Open tabs', history: 'History', bookmarks: 'Bookmarks' };
/** Nothing here changes the data it shows; each tab says so. */
const VIEW_ONLY = 'View only';

export interface ViewsOptions {
  /** The settings page puts its options first, under this tab. */
  options?: HTMLElement;
  unlocked: boolean;
  /** The tab to show first; anything unknown shows the first tab. */
  initial: string | null;
  /** Lets the page remember the chosen tab. */
  onSelect?: (view: string) => void;
  /** A Sync now button on Open tabs, for pages that don't have one of their own. */
  syncButton?: boolean;
}

export interface Views {
  element: HTMLElement;
  /** Redraws Open tabs from what the last sync stored, if it has been shown. */
  refreshOpenTabs(): Promise<void>;
}

const message = (err: unknown) => (err instanceof Error ? err.message : String(err));

/** The tab bar and its panels. Each data tab loads the first time it opens. */
export function renderViews(opts: ViewsOptions): Views {
  type View = DataView | 'options';
  const labels: Partial<Record<View, string>> = opts.options ? { options: 'Options', ...DATA_LABELS } : DATA_LABELS;
  const views = Object.keys(labels) as View[];
  const panels = Object.fromEntries(
    views.map((v) => [v, v === 'options' ? opts.options! : h('div', { className: 'stack' })]),
  ) as Record<View, HTMLElement>;
  const loaded = new Set<View>(['options']);
  let openTabsList: HTMLElement | undefined;

  const buttons = views.map((view) => {
    const button = h('button', { type: 'button', className: 'mode-tab', textContent: labels[view] });
    button.setAttribute('role', 'tab');
    button.onclick = () => {
      opts.onSelect?.(view);
      show(view);
    };
    return button;
  });
  const show = (view: View) => {
    views.forEach((v, i) => {
      buttons[i]!.setAttribute('aria-selected', String(v === view));
      buttons[i]!.classList.toggle('active', v === view);
      panels[v].hidden = v !== view;
    });
    if (loaded.has(view)) return;
    loaded.add(view);
    if (!opts.unlocked) {
      const what = view === 'tabs' ? 'open tabs' : view;
      render(panels[view], h('p', { className: 'muted', textContent: `Unlock to see your ${what}.` }));
    } else if (view === 'tabs') {
      openTabsList = h('div', {});
      void renderOpenTabs(panels.tabs, openTabsList, opts.syncButton === true);
    } else if (view === 'bookmarks') {
      void renderBookmarks(panels.bookmarks);
    } else if (view === 'history') {
      renderHistory(panels.history);
    }
  };
  const bar = h('div', { className: 'mode-tabs' }, ...buttons);
  bar.setAttribute('role', 'tablist');
  show(opts.initial && Object.hasOwn(labels, opts.initial) ? (opts.initial as View) : views[0]!);
  return {
    element: h('div', {}, bar, ...views.map((v) => panels[v])),
    refreshOpenTabs: async () => {
      if (openTabsList) await renderRemoteTabs(openTabsList);
    },
  };
}

// ---------------------------------------------------------------- open tabs

/** Devices whose tab list the user folded; remembered between openings of the popup and settings. */
const COLLAPSED_KEY = 'collapsedDevices';
function loadCollapsed(): Set<string> {
  try {
    return new Set(JSON.parse(localStorage.getItem(COLLAPSED_KEY) ?? '[]') as string[]);
  } catch {
    return new Set();
  }
}
function saveCollapsed(ids: Set<string>): void {
  try {
    localStorage.setItem(COLLAPSED_KEY, JSON.stringify([...ids]));
  } catch {
    // Not remembered; the list still works.
  }
}

/** A site's icon, or a letter badge when it has none or cannot be loaded. */
function siteIcon(url: string, favIconUrl?: string): HTMLElement {
  const badge = h('span', { className: 'badge', textContent: (hostOf(url)[0] ?? '•').toUpperCase() });
  if (!favIconUrl) return badge;
  const img = h('img', { src: favIconUrl, alt: '', referrerPolicy: 'no-referrer' });
  img.onerror = () => img.replaceWith(badge);
  return img;
}

async function renderOpenTabs(panel: HTMLElement, list: HTMLElement, withSyncButton: boolean): Promise<void> {
  const syncLine = h('span', { className: 'muted', textContent: VIEW_ONLY });
  const syncButton = h('button', { type: 'button', textContent: 'Sync now', hidden: !withSyncButton });
  syncButton.onclick = async () => {
    syncButton.disabled = true;
    try {
      const outcome = await send('syncNow', {});
      syncLine.className = outcome.error ? 'error' : 'muted';
      syncLine.textContent = outcome.error
        ? `Sync failed: ${outcome.error}`
        : `${VIEW_ONLY} · synced ${timeAgo(outcome.at)}`;
      await renderRemoteTabs(list);
    } finally {
      syncButton.disabled = false;
    }
  };
  render(panel, h('div', { className: 'row' }, syncLine, syncButton), list);
  try {
    await renderRemoteTabs(list);
  } catch (err) {
    render(list, h('p', { className: 'error', textContent: message(err) }));
  }
}

/** Each other device's open tabs, folded or not as the user left them. */
async function renderRemoteTabs(section: HTMLElement): Promise<void> {
  const devices = await send('getRemoteTabs', {});
  if (devices.length === 0) {
    render(section, h('p', { className: 'muted', textContent: 'No other devices have synced tabs yet.' }));
    return;
  }
  const collapsed = loadCollapsed();
  render(
    section,
    ...devices.map((d) => {
      const details = h(
        'details',
        { open: !collapsed.has(d.deviceId) },
        h('summary', { textContent: `${d.deviceName} · ${timeAgo(d.updated)} · ${d.windows.flat().length} tabs` }),
        h(
          'ul',
          { className: 'tabs' },
          ...d.windows
            .flat()
            .map((t) => h('li', {}, pageLink(t.url, t.title, undefined, siteIcon(t.url, t.favIconUrl)))),
        ),
      );
      details.ontoggle = () => {
        const ids = loadCollapsed();
        if (details.open) ids.delete(d.deviceId);
        else ids.add(d.deviceId);
        saveCollapsed(ids);
      };
      return details;
    }),
  );
}

// ---------------------------------------------------------------- history and bookmarks

/** A link that opens in a new tab, for plain web pages only. */
function pageLink(url: string, title: string, detail?: string, icon?: HTMLElement): HTMLElement {
  return h(
    'a',
    {
      href: url,
      title: url,
      onclick: (e: MouseEvent) => {
        e.preventDefault();
        // Re-checked here: only plain web pages are opened.
        if (isSyncableUrl(url)) void browser.tabs.create({ url });
      },
    },
    icon ?? null,
    h('span', { className: 'page-title', textContent: title }),
    detail ? h('span', { className: 'muted', textContent: detail }) : null,
  );
}

function hostOf(url: string): string {
  try {
    return new URL(url).hostname.replace(/^www\./, '');
  } catch {
    return '';
  }
}

/** "View only · loaded 2 min ago" and a Refresh button. */
function loadedLine(loadedAt: number, onRefresh: () => void): HTMLElement {
  return h(
    'div',
    { className: 'row' },
    h('span', { className: 'muted', textContent: `${VIEW_ONLY} · loaded ${timeAgo(loadedAt)}` }),
    h('button', { type: 'button', textContent: 'Refresh', onclick: onRefresh }),
  );
}

async function renderBookmarks(panel: HTMLElement, refresh = false): Promise<void> {
  render(panel, h('p', { className: 'muted', textContent: 'Loading bookmarks…' }));
  try {
    const { roots, loadedAt } = await send('browseBookmarks', { refresh });
    const reload = () => void renderBookmarks(panel, true);
    if (roots.length === 0) {
      render(panel, loadedLine(loadedAt, reload), h('p', { className: 'muted', textContent: 'No bookmarks yet.' }));
      return;
    }
    render(panel, loadedLine(loadedAt, reload), ...roots.map((root) => bookmarkNode(root, true)));
  } catch (err) {
    render(panel, h('p', { className: 'error', textContent: message(err) }));
  }
}

function bookmarkNode(node: BookmarkView, open = false): HTMLElement {
  if (node.kind === 'separator') return h('hr', { className: 'bookmark-separator' });
  if (node.kind === 'bookmark') return pageLink(node.url, node.title);
  return h(
    'details',
    { className: 'bookmark-folder', open },
    h('summary', { textContent: node.title || '(untitled folder)' }),
    h('div', { className: 'tabs' }, ...node.children.map((child) => bookmarkNode(child))),
  );
}

function historyRow(item: HistoryItemView): HTMLElement {
  return h('li', {}, pageLink(item.url, item.title, `${hostOf(item.url)} · ${timeAgo(item.lastVisit)}`));
}

/** Newest first; the next page loads as the end of the list scrolls into view. */
function renderHistory(panel: HTMLElement): void {
  let observer: IntersectionObserver | undefined;
  let shown = 0;
  let loading = false;
  const list = h('ul', { className: 'tabs history' });
  const status = h('p', { className: 'muted' });
  const sentinel = h('div', { className: 'sentinel' });
  const header = h('div', {});

  const load = async (request: { more?: boolean; refresh?: boolean }) => {
    if (loading) return;
    loading = true;
    status.className = 'muted';
    status.textContent = 'Loading…';
    try {
      const view = await send('browseHistory', request);
      if (request.refresh || shown > view.items.length) {
        list.replaceChildren();
        shown = 0;
      }
      list.append(...view.items.slice(shown).map(historyRow));
      shown = view.items.length;
      header.replaceChildren(loadedLine(view.loadedAt, () => void load({ refresh: true })));
      status.textContent = shown === 0 ? 'No history yet.' : '';
      if (view.hasMore) watch();
      else observer?.disconnect();
    } catch (err) {
      observer?.disconnect();
      status.className = 'error';
      status.textContent = message(err);
    } finally {
      loading = false;
    }
  };
  // Re-observing makes the observer report the sentinel again even if it never left the
  // viewport, so a page too short to scroll keeps loading until it fills the screen.
  const watch = () => {
    observer?.disconnect();
    observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting)) void load({ more: true });
      },
      { rootMargin: '400px 0px' },
    );
    observer.observe(sentinel);
  };

  render(panel, header, list, status, sentinel);
  void load({});
}
