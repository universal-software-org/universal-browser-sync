// View-only Open tabs | History | Bookmarks panels, shared by the popup and the settings page, and
// the popup's tab bar over them and Shared (tabs and files sent between this device and the others).
//
// The view-only three are the account's copy, fetched on demand by the background (see
// background/browse.ts), so they show other devices' data even where this browser doesn't sync
// that collection.
import type { ComponentChildren } from 'preact';
import { useEffect, useRef, useState } from 'preact/hooks';
import { browser } from 'wxt/browser';

import type { BookmarkView, HistoryView } from '@/background/browse';
import { send } from '@/lib/messages';
import { devicesItem, shareHistoryItem } from '@/lib/page-state';
import { Tabs } from '@/ui/components';
import { errorMessage, useAsync, useStorageItem } from '@/ui/hooks';
import { readLocal, writeLocal } from '@/ui/local-setting';
import { PageLink, openInTab } from '@/ui/page-link';
import { Shared } from '@/ui/shared';
import { timeAgo, useNow } from '@/ui/time';

export type DataView = 'tabs' | 'history' | 'bookmarks';
export type PopupView = DataView | 'shared';
export const DATA_VIEWS: readonly DataView[] = ['tabs', 'history', 'bookmarks'];
export const DATA_LABELS: Record<DataView, string> = { tabs: 'Open tabs', history: 'History', bookmarks: 'Bookmarks' };
/** Nothing here changes the data it shows; each tab says so. */
const VIEW_ONLY = 'View only';

/** Whether there is another device to send to or receive from, and how many received files wait to be saved. */
export function useSharing(unlocked: boolean): { canShare: boolean; waiting: number } {
  const devices = useStorageItem(devicesItem) ?? [];
  const history = useStorageItem(shareHistoryItem) ?? [];
  const waiting = history.filter((e) => e.direction === 'received' && e.status === 'received').length;
  return { canShare: unlocked && devices.some((d) => !d.current), waiting };
}

export function SharedLabel({ waiting }: { waiting: number }) {
  return (
    <>
      Shared
      {waiting > 0 && (
        <span class="count">
          {waiting}
          <span class="sr-only"> waiting</span>
        </span>
      )}
    </>
  );
}

/** One panel per tab. Each loads the first time it opens and stays loaded. */
export function Panels<T extends string>(props: {
  ids: readonly T[];
  selected: T;
  children: (id: T) => ComponentChildren;
}) {
  const visited = useRef(new Set<T>()).current;
  visited.add(props.selected);
  return (
    <>
      {props.ids.map((id) => (
        <div key={id} class="stack" hidden={id !== props.selected}>
          {visited.has(id) && props.children(id)}
        </div>
      ))}
    </>
  );
}

/**
 * One view of the account's copy. With `refresh`, the page has its own refresh control: the panel
 * loads again whenever the number moves, and shows no button of its own.
 */
export function DataPanel({ view, unlocked, refresh }: { view: DataView; unlocked: boolean; refresh?: number }) {
  if (!unlocked) return <p class="muted">Unlock to see your {view === 'tabs' ? 'open tabs' : view}.</p>;
  if (view === 'tabs') return <OpenTabs refresh={refresh} />;
  if (view === 'bookmarks') return <Bookmarks refresh={refresh} />;
  return <History refresh={refresh} />;
}

/** The popup's tab bar and panels. */
export function DataViews(props: {
  /** The tab to show first; anything unknown shows the first tab. */
  initial: string | null;
  /** Lets the page remember the chosen tab. */
  onSelect: (view: PopupView) => void;
  /** Views that can't work on this page: choosing one opens the settings page there instead. */
  elsewhere?: Partial<Record<PopupView, `/options.html${string}`>>;
  /** Moves when the popup's refresh button is used. */
  refresh: number;
}) {
  const { canShare, waiting } = useSharing(true);
  const views: readonly PopupView[] = canShare ? [...DATA_VIEWS, 'shared'] : DATA_VIEWS;
  // Kept while hidden (Shared, until the device list loads), and shown again if it comes back.
  const [chosen, setView] = useState(() => (props.initial ?? 'tabs') as PopupView);
  const view = views.includes(chosen) && !props.elsewhere?.[chosen] ? chosen : 'tabs';
  // A hidden panel keeps the number it last saw, so it asks again only once it is looked at.
  const seen = useRef<Partial<Record<PopupView, number>>>({}).current;
  seen[view] = props.refresh;
  return (
    <div>
      <Tabs
        tabs={views.map((v) => [v, v === 'shared' ? <SharedLabel waiting={waiting} /> : DATA_LABELS[v]] as const)}
        selected={view}
        onSelect={(v) => {
          const url = props.elsewhere?.[v];
          if (url) return void openInTab(browser.runtime.getURL(url));
          props.onSelect(v);
          setView(v);
        }}
      />
      <Panels ids={views} selected={view}>
        {(v) => (v === 'shared' ? <Shared /> : <DataPanel view={v} unlocked refresh={seen[v]} />)}
      </Panels>
    </div>
  );
}

// open tabs

/** Devices whose tab list the user folded; remembered between openings of the popup and settings. */
const COLLAPSED_KEY = 'collapsedDevices';
function loadCollapsed(): Set<string> {
  try {
    return new Set(JSON.parse(readLocal(COLLAPSED_KEY) ?? '[]') as string[]);
  } catch {
    return new Set();
  }
}
const saveCollapsed = (ids: Set<string>) => writeLocal(COLLAPSED_KEY, JSON.stringify([...ids]));

/** A site's letter badge. Avoids contacting third-party sites for favicons when opening the view. */
function SiteIcon({ url }: { url: string }) {
  return <span class="badge">{(hostOf(url)[0] ?? '•').toUpperCase()}</span>;
}

/**
 * When a device was last online, and when its tabs last changed. These differ: a device uploads
 * its tabs only when they change, but the server sees it every time it syncs anything. The
 * snapshot also proves the device was online then, which covers the server's few minutes of
 * delay in updating last seen.
 */
function deviceTimes(tabsUpdated: number, lastSeen: number | undefined, now: number) {
  const changed = timeAgo(tabsUpdated, now);
  // A removed device has no last seen; its snapshot's time is all there is.
  if (lastSeen === undefined) return { label: `tabs changed ${changed}`, title: undefined };
  // The longer detail goes in the tooltip, to keep the header short in the popup.
  return { label: `seen ${timeAgo(Math.max(lastSeen, tabsUpdated), now)}`, title: `Tabs changed ${changed}` };
}

function OpenTabs({ refresh }: { refresh?: number }) {
  const [refreshes, setRefreshes] = useState(0);
  const { value, error, loading } = useAsync(() => send('browseTabs', {}), [refreshes, refresh]);
  const registry = useStorageItem(devicesItem) ?? [];
  const lastSeen = new Map(registry.map((d) => [d.id, d.last_seen]));
  // A snapshot carries the name its device had when it uploaded; the registry has the current one.
  const names = new Map(registry.map((d) => [d.id, d.name]));
  const now = useNow();
  if (error) return <p class="error">{error}</p>;
  if (!value) return <p class="muted">Loading open tabs…</p>;
  const collapsed = loadCollapsed();
  return (
    <>
      <LoadedLine
        loadedAt={value.loadedAt}
        error={value.error}
        onRefresh={refresh === undefined ? () => setRefreshes((n) => n + 1) : undefined}
      />
      {loading && <p class="muted">Refreshing…</p>}
      <div>
        {value.devices.length === 0 && <p class="muted">No other devices have synced tabs yet.</p>}
        {value.devices.map((d) => {
          const tabs = d.windows.flat();
          const times = deviceTimes(d.updated, lastSeen.get(d.deviceId), now);
          return (
            <details
              key={d.deviceId}
              open={!collapsed.has(d.deviceId)}
              onToggle={(e) => {
                const ids = loadCollapsed();
                if (e.currentTarget.open) ids.delete(d.deviceId);
                else ids.add(d.deviceId);
                saveCollapsed(ids);
              }}
            >
              <summary title={times.title}>
                {`${names.get(d.deviceId) ?? d.deviceName} · ${tabs.length} ${tabs.length === 1 ? 'tab' : 'tabs'} `}
                <span class="muted">{`· ${times.label}`}</span>
              </summary>
              <ul class="tabs">
                {tabs.map((t, i) => (
                  <li key={`${i}:${t.url}`}>
                    <PageLink url={t.url} title={t.title} icon={<SiteIcon url={t.url} />} />
                  </li>
                ))}
              </ul>
            </details>
          );
        })}
      </div>
    </>
  );
}

// history and bookmarks

function hostOf(url: string): string {
  try {
    return new URL(url).hostname.replace(/^www\./, '');
  } catch {
    return '';
  }
}

/**
 * "View only · loaded 2 min ago" and a Refresh button; with `error`, the list below is the last
 * copy, so it says why it couldn't be updated.
 */
function LoadedLine(props: { loadedAt: number; error?: string; onRefresh?: () => void }) {
  const now = useNow();
  const loaded = `loaded ${timeAgo(props.loadedAt, now)}`;
  return (
    <div class="row">
      {props.error ? (
        <span class="error">{`${VIEW_ONLY} · couldn't update: ${props.error} · ${loaded}`}</span>
      ) : (
        <span class="muted">{`${VIEW_ONLY} · ${loaded}`}</span>
      )}
      {props.onRefresh && (
        <button type="button" onClick={props.onRefresh}>
          Refresh
        </button>
      )}
    </div>
  );
}

function Bookmarks({ refresh }: { refresh?: number }) {
  const [refreshes, setRefreshes] = useState(0);
  const { value, error, loading } = useAsync(
    () => send('browseBookmarks', { refresh: refreshes > 0 || (refresh ?? 0) > 0 }),
    [refreshes, refresh],
  );
  if (error) return <p class="error">{error}</p>;
  if (!value) return <p class="muted">Loading bookmarks…</p>;
  return (
    <>
      <LoadedLine
        loadedAt={value.loadedAt}
        error={value.error}
        onRefresh={refresh === undefined ? () => setRefreshes((n) => n + 1) : undefined}
      />
      {loading && <p class="muted">Refreshing…</p>}
      {value.roots.length === 0 && <p class="muted">No bookmarks yet.</p>}
      {value.roots.map((root, i) => (
        <BookmarkNode key={i} node={root} open />
      ))}
    </>
  );
}

function BookmarkNode({ node, open = false }: { node: BookmarkView; open?: boolean }) {
  if (node.kind === 'separator') return <hr class="bookmark-separator" />;
  if (node.kind === 'bookmark') return <PageLink url={node.url} title={node.title} />;
  return (
    <details class="bookmark-folder" open={open}>
      <summary>{node.title || '(untitled folder)'}</summary>
      <div class="tabs">
        {node.children.map((child, i) => (
          <BookmarkNode key={i} node={child} />
        ))}
      </div>
    </details>
  );
}

/** Newest first; the next page loads as the end of the list scrolls into view. */
function History({ refresh }: { refresh?: number }) {
  const [view, setView] = useState<HistoryView>();
  const [status, setStatus] = useState<{ text: string; error?: true }>({ text: 'Loading…' });
  const loading = useRef(false);
  const sentinel = useRef<HTMLDivElement>(null);
  const now = useNow();

  const load = async (request: { more?: boolean; refresh?: boolean }) => {
    if (loading.current) return;
    loading.current = true;
    setStatus({ text: 'Loading…' });
    try {
      const next = await send('browseHistory', request);
      setView(next);
      // A stale copy says why in the loaded line; the error flag also stops loading more pages.
      if (next.error) setStatus({ text: '', error: true });
      else setStatus({ text: next.items.length === 0 ? 'No history yet.' : '' });
    } catch (err) {
      setStatus({ text: errorMessage(err), error: true });
    } finally {
      loading.current = false;
    }
  };
  useEffect(() => void load(refresh ? { refresh: true } : {}), [refresh]);

  // A new observer after each page reports the sentinel again even if it never left the
  // viewport, so a page too short to scroll keeps loading until it fills the screen.
  useEffect(() => {
    if (!view?.hasMore || status.error) return;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((e) => e.isIntersecting)) void load({ more: true });
      },
      { rootMargin: '400px 0px' },
    );
    observer.observe(sentinel.current!);
    return () => observer.disconnect();
  }, [view, status.error]);

  return (
    <>
      <div>
        {view && (
          <LoadedLine
            loadedAt={view.loadedAt}
            error={view.error}
            onRefresh={refresh === undefined ? () => void load({ refresh: true }) : undefined}
          />
        )}
      </div>
      <ul class="tabs history">
        {/* Pages only ever add to the end, so a row's position is a stable key. */}
        {view?.items.map((item, i) => (
          <li key={i}>
            <PageLink
              url={item.url}
              title={item.title}
              detail={`${hostOf(item.url)} · ${timeAgo(item.lastVisit, now)}`}
            />
          </li>
        ))}
      </ul>
      <p class={status.error ? 'error' : 'muted'}>{status.text}</p>
      <div class="sentinel" ref={sentinel} />
    </>
  );
}
