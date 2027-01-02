// Open tabs: each device publishes a snapshot of its windows (ID = its device ID), then a small
// record per change (`<device ID>.<n>`, n from 1, see tabs-delta.ts). When those add up they are merged
// into one, which is the first again, or a new snapshot takes over if most tabs changed. A change names
// what it builds on, so the leftovers from before are ignored, and their records reused. Syncing only uploads this device's tabs; the
// Open tabs view fetches the others' when it opens (see background/browse.ts),
// so it works even where tabs sync is off. Turning tabs sync off deletes this
// device's snapshot from the server. Tabs are never mirrored into local windows.
import { TAB_FAVICON_URL_MAX, TAB_TITLE_MAX, TAB_URL_MAX } from '@/lib/limits';
import { sha256, toBase64 } from '@/lib/bytes';
import type { Collection, Outgoing } from '@/sync/engine';

import { type TabsDelta, applyDelta, diffWindows, parseDelta } from './tabs-delta';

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

/** What the server holds of this device: a snapshot and the changes after it. */
export interface TabsChain {
  base: string;
  /** The snapshot's tabs, which merged changes are told against. */
  baseWindows: TabEntry[][];
  /** What the next change builds on: the snapshot, or the changes last merged. */
  head: string;
  /** Change records in use. */
  seq: number;
  /** JSON sizes: of the snapshot, and of the changes together. */
  baseSize: number;
  changesSize: number;
  deviceName: string;
  week: number;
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
  /** Holds addresses and titles, so it must be kept in memory only. Lost: the next upload is a snapshot. */
  chain: Item<TabsChain | null>;
  /** How many change records the server may hold, to delete them all when sharing stops. */
  changeRecords: Item<number>;
  now?(): number;
  /** Changes before they are merged. */
  maxChanges?: number;
}

export const TABS_SCHEMA = 1;
/** Tabs of devices that stop syncing expire after three weeks. */
const TTL_SECS = 21 * 24 * 3600;
/**
 * An unchanged snapshot is uploaded again this often, well before it expires, so a browser left with
 * the same tabs doesn't vanish from the others.
 */
const REFRESH_MS = 7 * 24 * 3600 * 1000;
/** Stands in for a digest while the server's copy is uncertain, as when an answer is lost; no snapshot has this digest. */
const UNCONFIRMED = 'deleting';
/** After this many, the changes are merged. */
export const MAX_CHANGES = 64;
/** As they are once they add up to more than twice the snapshot and this: whoever looks at the tabs downloads both. */
const CHANGES_SIZE = 32 * 1024;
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

  /** What `lastUpload` and `chain` become once the server has what `collectOutgoing` returned. */
  private sent: { digest: string; chain: TabsChain } | undefined;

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
      // Nor may a change build on it.
      await this.deps.chain.setValue(null);
      this.sent = undefined;
      const changes = await this.deps.changeRecords.getValue();
      const ids = Array.from({ length: changes }, (_, i) => changeId(this.deps.deviceId, i + 1));
      return [this.deps.deviceId, ...ids].map((id) => ({ id, data: null }));
    }
    const tabs = await this.deps.readTabs();
    // No browser window, only installed web apps or private windows: keep the last
    // snapshot instead of replacing it with an empty one.
    if (!tabs.some((t) => !t.incognito)) return [];
    const windows = snapshotWindows(tabs);
    const last = await this.deps.lastUpload.getValue();
    const updated = this.deps.now ? this.deps.now() : Date.now();
    const digest = await snapshotDigest(this.deps.deviceName, windows, updated);
    if (digest === last) return [];
    // If the answer is lost the server may hold a snapshot this device never heard of, not the one it
    // last heard the server took: stopping sharing must still delete it, and tabs that go back to
    // the old snapshot must still replace it.
    await this.deps.lastUpload.setValue(UNCONFIRMED);
    const change = last === null ? undefined : await this.change(windows, updated);
    if (change) {
      const { seq } = change.chain;
      // First: if the answer is lost, the record may be there and must be deleted one day.
      if (seq > (await this.deps.changeRecords.getValue())) await this.deps.changeRecords.setValue(seq);
      this.sent = { digest, chain: change.chain };
      return [{ id: changeId(this.deps.deviceId, seq), data: change.data, ttlSecs: TTL_SECS }];
    }
    const base = crypto.randomUUID();
    const record: TabsRecord & { base: string } = {
      deviceId: this.deps.deviceId,
      deviceName: this.deps.deviceName,
      browser: this.deps.browser,
      updated,
      windows,
      base,
    };
    // If the answer is lost the old snapshot may be gone, so nothing may build on it.
    await this.deps.chain.setValue(null);
    const { deviceName } = this.deps;
    const baseSize = JSON.stringify(record).length;
    const week = weekOf(updated);
    const chain = {
      base,
      baseWindows: windows,
      head: base,
      seq: 0,
      baseSize,
      changesSize: 0,
      deviceName,
      week,
      windows,
    };
    this.sent = { digest, chain };
    return [{ id: this.deps.deviceId, data: record, ttlSecs: TTL_SECS }];
  }

  /**
   * What changed since the last upload the server confirmed, if that is worth sending instead of a
   * snapshot. A change whose answer was lost is replaced by the next one, which has the same number.
   */
  private async change(
    windows: TabEntry[][],
    updated: number,
  ): Promise<{ data: TabsDelta; chain: TabsChain } | undefined> {
    const chain = await this.deps.chain.getValue();
    if (!chain) return undefined;
    // The name is only in the snapshot, and the snapshot has to be renewed before it expires.
    if (chain.deviceName !== this.deps.deviceName || chain.week !== weekOf(updated)) return undefined;
    const seq = chain.seq + 1;
    const data: TabsDelta = { base: chain.head, updated, windows: diffWindows(chain.windows, windows) };
    const size = JSON.stringify(data).length;
    const changesSize = chain.changesSize + size;
    if (
      seq <= (this.deps.maxChanges ?? MAX_CHANGES) &&
      size < chain.baseSize &&
      changesSize <= Math.max(chain.baseSize * 2, CHANGES_SIZE)
    ) {
      return { data, chain: { ...chain, seq, changesSize, windows } };
    }

    const head = crypto.randomUUID();
    const merged: TabsDelta = {
      base: chain.base,
      head,
      updated,
      windows: diffWindows(chain.baseWindows, windows),
    };
    const mergedSize = JSON.stringify(merged).length;
    if (mergedSize * 2 > chain.baseSize) return undefined;
    // If the answer is lost the first change may be gone, so nothing may build on the ones after it:
    // the next upload has to merge as well.
    await this.deps.chain.setValue({ ...chain, seq: Number.MAX_SAFE_INTEGER });
    return { data: merged, chain: { ...chain, head, seq: 1, changesSize: mergedSize, windows } };
  }

  async forgetRemote(): Promise<void> {
    await this.deps.lastUpload.setValue(null);
  }

  async onUploaded(): Promise<void> {
    const { sent } = this;
    if (sent) {
      await this.deps.chain.setValue(sent.chain);
      await this.deps.lastUpload.setValue(sent.digest);
    } else {
      await this.deps.chain.setValue(null);
      await this.deps.changeRecords.setValue(0);
      await this.deps.lastUpload.setValue(null);
    }
  }
}

/** The record of a device's `seq`th change since its snapshot. Device IDs have no dots. */
function changeId(deviceId: string, seq: number): string {
  return `${deviceId}.${seq}`;
}

function weekOf(ms: number): number {
  return Math.floor(ms / REFRESH_MS);
}

/** Puts the records of the collection (payloads by ID) together into each device's tabs as last uploaded. */
export function joinTabs(records: Map<string, unknown>): TabsRecord[] {
  return [...records].flatMap(([id, data]) => {
    if (id.includes('.')) return [];
    let device = parseTabsRecord(data, id);
    if (!device) return [];
    const { base, windows } = data as { base?: unknown; windows: unknown[] };
    let head = base;
    // Changes count tabs in the windows as they were written, so check the tabs only at the end.
    let raw = windows.filter(Array.isArray) as unknown[][];
    let { updated } = device;
    for (let seq = 1; seq <= MAX_CHANGES; seq++) {
      const delta = parseDelta(records.get(changeId(id, seq)));
      if (!delta || delta.base !== head) break;
      const next = applyDelta(raw, delta);
      if (!next) break;
      raw = next;
      head = delta.head ?? head;
      ({ updated } = delta);
    }
    device = parseTabsRecord({ ...(data as object), updated, windows: raw }, id);
    return device ? [device] : [];
  });
}

/** Identifies a snapshot, and the week it was uploaded in, without keeping its URLs and titles on disk. */
async function snapshotDigest(deviceName: string, windows: TabEntry[][], updated: number): Promise<string> {
  return toBase64(await sha256(JSON.stringify([deviceName, windows, weekOf(updated)])));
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
