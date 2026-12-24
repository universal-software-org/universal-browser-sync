// Open tabs: each device publishes one record (ID = its device ID) holding a
// snapshot of its windows. Syncing only uploads this device's snapshot; the
// Open tabs view fetches the others' when it opens (see background/browse.ts),
// so it works even where tabs sync is off. Turning tabs sync off deletes this
// device's snapshot from the server. Tabs are never mirrored into local windows.
import { TAB_FAVICON_URL_MAX, TAB_TITLE_MAX, TAB_URL_MAX } from '@/lib/limits';
import { sha256, toBase64 } from '@/lib/bytes';
import type { Collection, Outgoing } from '@/sync/engine';

export interface TabEntry {
  url: string;
  title: string;
  favIconUrl?: string;
  pinned: boolean;
}

export interface TabsRecord {
  deviceId: string;
  deviceName: string;
  browser: string;
  /** Milliseconds since the epoch when the snapshot was taken. */
  updated: number;
  windows: TabEntry[][];
}

/** What the collection needs from a browser tab. */
export interface RawTab {
  windowId: number;
  index: number;
  url?: string;
  title?: string;
  favIconUrl?: string;
  pinned: boolean;
  incognito: boolean;
  lastAccessed?: number;
}

interface Item<T> {
  getValue(): Promise<T>;
  setValue(value: T): Promise<void>;
}

export interface TabsDeps {
  deviceId: string;
  deviceName: string;
  browser: string;
  /** Tabs in browser windows, not those of installed web apps or popups. */
  readTabs(): Promise<RawTab[]>;
  /** Off: delete this device's snapshot from the server instead of uploading one. */
  shared: boolean;
  lastUpload: Item<string | null>;
  now?(): number;
}

export const TABS_SCHEMA = 1;
/** Snapshots from devices that stop syncing expire after three weeks. */
const TTL_SECS = 21 * 24 * 3600;
/**
 * An unchanged snapshot is uploaded again this often, well before it expires, so a browser left with
 * the same tabs doesn't vanish from the others.
 */
const REFRESH_MS = 7 * 24 * 3600 * 1000;
/** Stands in for a digest while the server's copy is uncertain, as when an answer is lost; no snapshot has this digest. */
const UNCONFIRMED = 'deleting';
/** Stays well under the server's 256 KiB record limit after encryption. */
const MAX_SNAPSHOT_BYTES = 200 * 1024;

/** Only these can be reopened from another browser. */
export function isSyncableUrl(url: string): boolean {
  return /^https?:\/\//i.test(url) && url.length <= TAB_URL_MAX;
}

export class TabsCollection implements Collection {
  readonly name = 'tabs';
  readonly schema = TABS_SCHEMA;
  readonly publishOnly = true;

  constructor(private readonly deps: TabsDeps) {}

  /** Other devices' snapshots are fetched by the Open tabs view, not kept here. */
  async applyIncoming(): Promise<void> {}

  async collectOutgoing(): Promise<Outgoing[]> {
    if (!this.deps.shared) {
      // Nothing to delete unless a snapshot was uploaded since the last deletion.
      if ((await this.deps.lastUpload.getValue()) === null) return [];
      // If the deletion's answer is lost, the snapshot may be gone while the old digest still stands:
      // sharing again must not take the unchanged snapshot for one the server already has.
      await this.deps.lastUpload.setValue(UNCONFIRMED);
      return [{ id: this.deps.deviceId, data: null }];
    }
    const tabs = await this.deps.readTabs();
    // No browser window, only installed web apps or private windows: keep the last
    // snapshot instead of replacing it with an empty one.
    if (!tabs.some((t) => !t.incognito)) return [];
    const windows = snapshotWindows(tabs);
    const last = await this.deps.lastUpload.getValue();
    const updated = (this.deps.now ?? Date.now)();
    if ((await snapshotDigest(this.deps.deviceName, windows, updated)) === last) return [];
    // If the answer is lost the server may hold a snapshot this device never heard of, not the one it
    // last heard the server took: stopping sharing must still delete it, and tabs that go back to
    // the old snapshot must still replace it.
    await this.deps.lastUpload.setValue(UNCONFIRMED);
    const record: TabsRecord = {
      deviceId: this.deps.deviceId,
      deviceName: this.deps.deviceName,
      browser: this.deps.browser,
      updated,
      windows,
    };
    return [{ id: this.deps.deviceId, data: record, ttlSecs: TTL_SECS }];
  }

  async forgetRemote(): Promise<void> {
    await this.deps.lastUpload.setValue(null);
  }

  async onUploaded(records: Outgoing[]): Promise<void> {
    const record = records[0]?.data as TabsRecord | null | undefined;
    if (record === null) await this.deps.lastUpload.setValue(null);
    else if (record)
      await this.deps.lastUpload.setValue(await snapshotDigest(record.deviceName, record.windows, record.updated));
  }
}

/** Identifies a snapshot, and the week it was uploaded in, without keeping its URLs and titles on disk. */
async function snapshotDigest(deviceName: string, windows: TabEntry[][], updated: number): Promise<string> {
  return toBase64(await sha256(JSON.stringify([deviceName, windows, Math.floor(updated / REFRESH_MS)])));
}

/** Groups syncable, non-private tabs by window in tab order, dropping the
 *  least recently used tabs if the snapshot would be too large. */
export function snapshotWindows(tabs: RawTab[]): TabEntry[][] {
  let kept = tabs.filter((t) => !t.incognito && t.url && isSyncableUrl(t.url));
  const build = () => {
    const byWindow = new Map<number, RawTab[]>();
    for (const t of [...kept].sort((a, b) => a.windowId - b.windowId || a.index - b.index)) {
      byWindow.set(t.windowId, [...(byWindow.get(t.windowId) ?? []), t]);
    }
    return [...byWindow.values()].map((ts) => ts.map(toEntry));
  };
  let windows = build();
  while (kept.length > 0 && JSON.stringify(windows).length > MAX_SNAPSHOT_BYTES) {
    const byAge = [...kept].sort((a, b) => (a.lastAccessed ?? 0) - (b.lastAccessed ?? 0));
    const drop = new Set(byAge.slice(0, Math.max(1, Math.ceil(kept.length / 10))));
    kept = kept.filter((t) => !drop.has(t));
    windows = build();
  }
  return windows;
}

function toEntry(t: RawTab): TabEntry {
  const entry: TabEntry = { url: t.url!, title: (t.title || t.url!).slice(0, TAB_TITLE_MAX), pinned: t.pinned };
  // data: favicons can be huge; other devices can refetch normal URLs.
  if (t.favIconUrl && /^https?:\/\//i.test(t.favIconUrl) && t.favIconUrl.length <= TAB_FAVICON_URL_MAX) {
    entry.favIconUrl = t.favIconUrl;
  }
  return entry;
}

/** Validates a decrypted snapshot from another device, keeping only safe fields. */
export function parseTabsRecord(data: unknown, id: string): TabsRecord | null {
  if (typeof data !== 'object' || data === null) return null;
  const d = data as Record<string, unknown>;
  if (
    d.deviceId !== id ||
    typeof d.deviceName !== 'string' ||
    typeof d.updated !== 'number' ||
    !Number.isFinite(d.updated)
  )
    return null;
  if (!Array.isArray(d.windows)) return null;
  const windows = d.windows
    .filter(Array.isArray)
    .map((w: unknown[]) =>
      w.flatMap((t): TabEntry[] => {
        if (typeof t !== 'object' || t === null) return [];
        const tab = t as Record<string, unknown>;
        if (typeof tab.url !== 'string' || !isSyncableUrl(tab.url)) return [];
        const entry: TabEntry = {
          url: tab.url,
          title: typeof tab.title === 'string' ? tab.title.slice(0, TAB_TITLE_MAX) : tab.url.slice(0, TAB_TITLE_MAX),
          pinned: tab.pinned === true,
        };
        if (
          typeof tab.favIconUrl === 'string' &&
          /^https?:\/\//i.test(tab.favIconUrl) &&
          tab.favIconUrl.length <= TAB_FAVICON_URL_MAX
        )
          entry.favIconUrl = tab.favIconUrl;
        return [entry];
      }),
    )
    .filter((w) => w.length > 0);
  return {
    deviceId: id,
    deviceName: d.deviceName.slice(0, 64),
    browser: typeof d.browser === 'string' ? d.browser : 'other',
    updated: d.updated,
    windows,
  };
}
