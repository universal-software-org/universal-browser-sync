// View-only Open tabs | History | Bookmarks tabs, shared by the popup and the settings page, and
// a Files tab to send files when another device accepts them.
//
// The view-only three are the account's copy, fetched on demand by the background (see
// background/browse.ts), so they show other devices' data even where this browser doesn't sync
// that collection.
import type { ComponentChildren } from 'preact';
import { useEffect, useRef, useState } from 'preact/hooks';
import { browser } from 'wxt/browser';

import type { BookmarkView, HistoryView } from '@/background/browse';
import { isSyncableUrl } from '@/collections/tabs';
import { send } from '@/lib/messages';
import { accountLimitsItem, devicesItem } from '@/lib/page-state';
import { Tabs } from '@/ui/components';
import { errorMessage, useAsync, useStorageItem } from '@/ui/hooks';
import { SendFiles } from '@/ui/send-files';
import { timeAgo, useNow } from '@/ui/time';

export type DataView = 'tabs' | 'history' | 'bookmarks';
type View = DataView | 'files' | 'options' | 'about';
const DATA_LABELS: Record<DataView, string> = { tabs: 'Open tabs', history: 'History', bookmarks: 'Bookmarks' };
/** Nothing here changes the data it shows; each tab says so. */
const VIEW_ONLY = 'View only';

export interface DataViewsProps {
  /** The settings page puts its options first, under this tab. */
  options?: ComponentChildren;
  /** The settings page's About tab, last. */
  about?: ComponentChildren;
  unlocked: boolean;
  /** The tab to show first; anything unknown shows the first tab. */
  initial: string | null;
  /** Lets the page remember the chosen tab. */
  onSelect?: (view: string) => void;
}

/** The tab bar and its panels. Each panel loads the first time it opens and stays loaded. */
export function DataViews(props: DataViewsProps) {
  // Files shows while some other device accepts them, and the account may send them.
  const maxFileBytes = useStorageItem(accountLimitsItem)?.maxFileBytes ?? 0;
  const devices = useStorageItem(devicesItem) ?? [];
  const canSendFiles = props.unlocked && maxFileBytes > 0 && devices.some((d) => !d.current && d.receivesFiles);
  const labels: Partial<Record<View, string>> = {
    ...(props.options && { options: 'Options' }),
    ...DATA_LABELS,
    ...(canSendFiles && { files: 'Files' }),
    ...(props.about && { about: 'About' }),
  };
  const views = Object.keys(labels) as View[];
  // Kept while hidden (Files, until the device list loads), and shown again if it comes back.
  const [chosen, setView] = useState<View>(() => (props.initial as View | null) ?? views[0]!);
  const view = Object.hasOwn(labels, chosen) ? chosen : views[0]!;
  const visited = useRef(new Set<View>()).current;
  visited.add(view);

  const panel = (v: View): ComponentChildren => {
    if (v === 'options') return props.options;
    if (v === 'about') return props.about;
    if (v === 'files') return <SendFiles />;
    if (!props.unlocked) return <p class="muted">Unlock to see your {v === 'tabs' ? 'open tabs' : v}.</p>;
    if (v === 'tabs') return <OpenTabs />;
    if (v === 'bookmarks') return <Bookmarks />;
    return <History />;
  };
  return (
    <div>
      <Tabs
        tabs={views.map((v) => [v, labels[v]!] as const)}
        selected={view}
        onSelect={(v) => {
          props.onSelect?.(v);
          setView(v);
        }}
      />
      {views.map((v) => (
        <div key={v} class="stack" hidden={v !== view}>
          {visited.has(v) && panel(v)}
        </div>
      ))}
    </div>
  );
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
function SiteIcon({ url, favIconUrl }: { url: string; favIconUrl?: string }) {
  const [broken, setBroken] = useState(false);
  if (!favIconUrl || broken) return <span class="badge">{(hostOf(url)[0] ?? '•').toUpperCase()}</span>;
  return <img src={favIconUrl} alt="" referrerpolicy="no-referrer" onError={() => setBroken(true)} />;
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

function OpenTabs() {
  const [refreshes, setRefreshes] = useState(0);
  const { value, error, loading } = useAsync(() => send('browseTabs', {}), [refreshes]);
  const lastSeen = new Map((useStorageItem(devicesItem) ?? []).map((d) => [d.id, d.last_seen]));
  const now = useNow();
  if (error) return <p class="error">{error}</p>;
  if (!value) return <p class="muted">Loading open tabs…</p>;
  const collapsed = loadCollapsed();
  return (
    <>
      <LoadedLine loadedAt={value.loadedAt} error={value.error} onRefresh={() => setRefreshes((n) => n + 1)} />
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
                {`${d.deviceName} · ${tabs.length} tabs `}
                <span class="muted">{`· ${times.label}`}</span>
              </summary>
              <ul class="tabs">
                {tabs.map((t, i) => (
                  <li key={`${i}:${t.url}`}>
                    <PageLink url={t.url} title={t.title} icon={<SiteIcon url={t.url} favIconUrl={t.favIconUrl} />} />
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

// ---------------------------------------------------------------- history and bookmarks

/** A link that opens in a new tab, for plain web pages only. */
function PageLink(props: { url: string; title: string; detail?: string; icon?: ComponentChildren }) {
  return (
    <a
      href={props.url}
      title={props.url}
      onClick={(e) => {
        e.preventDefault();
        // Re-checked here: only plain web pages are opened.
        if (isSyncableUrl(props.url)) void browser.tabs.create({ url: props.url });
      }}
    >
      {props.icon}
      <span class="page-title">{props.title}</span>
      {props.detail && <span class="muted">{props.detail}</span>}
    </a>
  );
}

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
function LoadedLine(props: { loadedAt: number; error?: string; onRefresh: () => void }) {
  const now = useNow();
  const loaded = `loaded ${timeAgo(props.loadedAt, now)}`;
  return (
    <div class="row">
      {props.error ? (
        <span class="error">{`${VIEW_ONLY} · couldn't update: ${props.error} · ${loaded}`}</span>
      ) : (
        <span class="muted">{`${VIEW_ONLY} · ${loaded}`}</span>
      )}
      <button type="button" onClick={props.onRefresh}>
        Refresh
      </button>
    </div>
  );
}

function Bookmarks() {
  const [refreshes, setRefreshes] = useState(0);
  const { value, error, loading } = useAsync(() => send('browseBookmarks', { refresh: refreshes > 0 }), [refreshes]);
  if (error) return <p class="error">{error}</p>;
  if (!value) return <p class="muted">Loading bookmarks…</p>;
  return (
    <>
      <LoadedLine loadedAt={value.loadedAt} error={value.error} onRefresh={() => setRefreshes((n) => n + 1)} />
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
function History() {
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
  useEffect(() => void load({}), []);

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
          <LoadedLine loadedAt={view.loadedAt} error={view.error} onRefresh={() => void load({ refresh: true })} />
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
