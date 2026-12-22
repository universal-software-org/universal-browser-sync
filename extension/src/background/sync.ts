// Decides when to sync and runs the engine over the enabled collections.
//
// A local change syncs only its own collection, uploading first; a full sync
// (periodic, on reconnect, on request) syncs everything and then runs the
// after-sync work (device list, commands). Server load scales with these
// requests, so a sync does only what its trigger needs.
import { hasPermission } from '@/lib/optional-permissions';
import { browser } from 'wxt/browser';

import {
  ApiError,
  type StateResponse,
  type SyncClient,
  isClientTooOld,
  isCollectionDenied,
  isMoved,
  isMoving,
  isNetworkError,
  isRevoked,
} from '@/api/client';
import { type BookmarkNode, BookmarksCollection, type BookmarksApi } from '@/collections/bookmarks';
import { EchoGuard, HistoryCollection, type HistoryApi, HistoryTracker, historyWindowMs } from '@/collections/history';
import { TabsCollection, type RawTab } from '@/collections/tabs';
import type { AccountKey } from '@/crypto';
import { LOCAL_BOOKMARKS, clearBookmarkState, createBookmarkStore } from '@/lib/bookmark-store';
import { type HistoryStore, idbHistoryStore } from '@/lib/history-store';
import { type HistoryQueueKey, historyQueueKey } from '@/lib/history-queue-key';
import {
  type CollectionSettings,
  collectionSettingsItem,
  cursorsItem,
  historyImportedItem,
  lastTabsUploadItem,
  saveAccountLimits,
  tabsEpochItem,
} from '@/lib/storage';
import {
  type AccountLimits,
  type AccountState,
  type LastSync,
  accountItem,
  accountLimitsItem,
  lastSyncItem,
  updateNoticeItem,
} from '@/lib/page-state';
import {
  type Collection,
  SyncEngine,
  type SyncOptions,
  forgetStoredCursor,
  storageCursorStore,
  whileNotSyncing,
} from '@/sync/engine';

import { type AccountManager, type BrowserName, NotUnlockedError } from './account';

const PERIODIC_ALARM = 'ubs-periodic-sync';
/**
 * The periodic sync is a fallback for missed push messages. While the push
 * channel is up it runs every 15 minutes instead of every 5 (the alarm still
 * fires every 5, and skips; a minute's slack allows for late alarms).
 */
const FULL_SYNC_WHILE_PUSH_UP_MS = 14 * 60_000;
/** Being unreachable longer than this counts as a problem, not a blip. */
const OFFLINE_ERROR_AFTER_MS = 30 * 60_000;
const TAB_CHANGE_DEBOUNCE_MS = 5_000;
const TAB_TITLE_DEBOUNCE_MS = 60_000;
const HISTORY_CHANGE_DEBOUNCE_MS = 15_000;
const BOOKMARK_CHANGE_DEBOUNCE_MS = 5_000;
/** The server's Retry-After while an account is copied to another cell. */
const MOVING_RETRY_MS = 5_000;
/** How long the account's limits are trusted before a sync asks for them again. */
const LIMITS_MAX_AGE_MS = 60 * 60_000;

export interface SyncHooks {
  /** Runs immediately when `/v1/state` returns, before collections sync. */
  onState?: (state: StateResponse) => Promise<void>;
  /** Runs after every full sync, successful or not. `usedState` is true when `/v1/state` already ran `onState`. */
  afterSync?: (usedState: boolean) => Promise<void>;
  /** Runs after every sync of only some collections, successful or not. */
  afterPartialSync?: () => Promise<void>;
  /** Whether the push channel is up, so the periodic sync can run less often. */
  pushConnected?: () => boolean;
}

export class Syncer {
  private timer: ReturnType<typeof setTimeout> | undefined;
  private timerDue = Infinity;
  /** The collections the pending timer will sync. */
  private pending = new Set<string>();
  private onState: (state: StateResponse) => Promise<void> = async () => undefined;
  private afterSync: (usedState: boolean) => Promise<void> = async () => undefined;
  private afterPartialSync: () => Promise<void> = async () => undefined;
  private pushConnected: () => boolean = () => false;
  /** When the last full sync started; 0 after the background restarts. */
  private lastFullSync = 0;
  /** In-flight `syncAll` run, so concurrent triggers take turns and queue at most one follow-up. */
  private fullSyncRun: Promise<LastSync> | undefined;
  private fullSyncAgain = false;
  readonly historyGuard = new EchoGuard();
  private readonly historyTracker: HistoryTracker;

  constructor(
    private readonly account: AccountManager,
    private readonly browserName: BrowserName,
    private readonly historyStore: HistoryStore = idbHistoryStore,
    private readonly queueKey: HistoryQueueKey = historyQueueKey,
  ) {
    this.historyTracker = new HistoryTracker(historyStore, this.historyGuard, () => historyImportedItem.setValue(0));
  }

  /**
   * History sync was switched off: forget the queue and the mirror, so no record of it stays on
   * this device. Switching it back on reads the collection from the start and queues local history
   * again.
   */
  async forgetHistory(): Promise<void> {
    await whileNotSyncing('history', async () => {
      await this.historyStore.clearQueue();
      await this.historyStore.clearMirror();
      await forgetCursor('history');
    });
  }

  /**
   * Bookmark sync was switched off: forget everything it kept. Switching it back on is a first
   * sync, which matches identical local and account bookmarks instead of copying them. Without the
   * old state it can't tell what changed on which side meanwhile, so bookmarks deleted elsewhere
   * come back, and ones renamed or moved on either side appear in both versions.
   */
  async forgetBookmarks(): Promise<void> {
    await whileNotSyncing('bookmarks', async () => {
      await clearBookmarkState();
      await forgetCursor('bookmarks');
    });
  }

  /** Registers alarms and browser event listeners. Call once at background startup. */
  start(hooks: SyncHooks = {}): void {
    if (hooks.onState) this.onState = hooks.onState;
    if (hooks.afterSync) this.afterSync = hooks.afterSync;
    if (hooks.afterPartialSync) this.afterPartialSync = hooks.afterPartialSync;
    if (hooks.pushConnected) this.pushConnected = hooks.pushConnected;
    void browser.alarms.get(PERIODIC_ALARM).then((existing) => {
      if (!existing) void browser.alarms.create(PERIODIC_ALARM, { periodInMinutes: 5 });
    });
    browser.alarms.onAlarm.addListener((alarm) => {
      if (alarm.name !== PERIODIC_ALARM) return;
      if (this.pushConnected() && Date.now() - this.lastFullSync < FULL_SYNC_WHILE_PUSH_UP_MS) return;
      void this.syncAll();
    });

    const tabsChanged = () => this.schedule(TAB_CHANGE_DEBOUNCE_MS, 'tabs');
    browser.tabs.onCreated.addListener(tabsChanged);
    browser.tabs.onRemoved.addListener(tabsChanged);
    // Not every mobile browser has these.
    browser.tabs.onMoved?.addListener(tabsChanged);
    browser.tabs.onAttached?.addListener(tabsChanged);
    browser.tabs.onUpdated.addListener((_id, change) => {
      if (change.url !== undefined || change.pinned !== undefined) tabsChanged();
      else if (change.title !== undefined) this.schedule(TAB_TITLE_DEBOUNCE_MS, 'tabs');
    });

    // History and bookmarks are optional permissions, so their APIs may not exist
    // yet; listen once they do (now, or when the user grants them later).
    this.watchBookmarks();
    this.watchHistory();
    browser.permissions.onAdded.addListener(() => {
      this.watchBookmarks();
      this.watchHistory();
    });
    void this.syncAll();
  }

  private watching = { bookmarks: false, history: false };

  /** Bookmark changes are found by diffing the tree, so events only schedule a sync. */
  private watchBookmarks(): void {
    if (this.watching.bookmarks || !browser.bookmarks) return;
    this.watching.bookmarks = true;
    const changed = () => this.schedule(BOOKMARK_CHANGE_DEBOUNCE_MS, 'bookmarks');
    browser.bookmarks.onCreated.addListener(changed);
    browser.bookmarks.onRemoved.addListener(changed);
    browser.bookmarks.onChanged.addListener(changed);
    browser.bookmarks.onMoved.addListener(changed);
    browser.bookmarks.onChildrenReordered?.addListener(changed);
  }

  private watchHistory(): void {
    if (this.watching.history || !browser.history) return;
    this.watching.history = true;
    browser.history.onVisited.addListener((item) => void this.onHistoryChange(() => this.historyTracker.visited(item)));
    browser.history.onVisitRemoved.addListener(
      (removal) => void this.onHistoryChange(() => this.historyTracker.removed(removal)),
    );
  }

  private async onHistoryChange(record: () => Promise<boolean>): Promise<void> {
    if (!(await accountItem.getValue()) || !(await collectionSettingsItem.getValue()).history) return;
    if (await record()) this.schedule(HISTORY_CHANGE_DEBOUNCE_MS, 'history');
  }

  /** Runs a debounced sync now, if one is waiting. For moments the browser may be about to stop. */
  flush(): void {
    if (this.timer === undefined) return;
    clearTimeout(this.timer);
    this.runPending();
  }

  /** Syncs `collection` after `ms`, together with whatever else is pending, unless due sooner. */
  private schedule(ms: number, collection: string): void {
    this.pending.add(collection);
    const due = Date.now() + ms;
    if (this.timer !== undefined && this.timerDue <= due) return;
    clearTimeout(this.timer);
    this.timerDue = due;
    this.timer = setTimeout(() => this.runPending(), ms);
  }

  private runPending(): void {
    this.timer = undefined;
    this.timerDue = Infinity;
    const names = [...this.pending];
    this.pending.clear();
    // These changes are local, so an upload can go first.
    if (names.length > 0) void this.syncSome(names, { uploadFirst: true });
  }

  /** Offline is expected now and then, so it is shown quietly until it has lasted a while. */
  private async unreachable(): Promise<LastSync> {
    const previous = await lastSyncItem.getValue();
    const since = previous?.offlineSince ?? Date.now();
    const outcome: LastSync = { at: previous?.at ?? 0, offline: true, offlineSince: since };
    if (Date.now() - since > OFFLINE_ERROR_AFTER_MS) outcome.error = "Can't reach the server";
    return outcome;
  }

  /** Syncs every collection. Never throws; the outcome is recorded as LastSync.
   *  Concurrent calls take turns and queue at most one follow-up run. */
  syncAll(): Promise<LastSync> {
    if (this.fullSyncRun) {
      this.fullSyncAgain = true;
      return this.fullSyncRun;
    }
    this.fullSyncRun = (async () => {
      let outcome: LastSync = { at: 0 };
      try {
        do {
          this.fullSyncAgain = false;
          this.lastFullSync = Date.now();
          const res = await this.syncCollections(undefined, { checkFirst: true });
          outcome = res.outcome;
          await this.afterSync(res.usedState).catch((err: unknown) =>
            console.warn('[ubs] after-sync hook failed', err),
          );
        } while (this.fullSyncAgain);
      } finally {
        this.fullSyncRun = undefined;
      }
      return outcome;
    })();
    return this.fullSyncRun;
  }

  /**
   * Syncs only the named collections (those enabled), without the after-sync
   * work. With `uploadFirst`, for local changes: a collection with nothing to
   * upload makes no request. Never throws; the outcome is recorded as LastSync.
   */
  async syncSome(names: string[], options: SyncOptions = {}): Promise<LastSync> {
    const { outcome } = await this.syncCollections(new Set(names), options);
    await this.afterPartialSync().catch((err: unknown) => console.warn('[ubs] after-sync hook failed', err));
    return outcome;
  }

  /** The account's limits, fetched again once they are an hour old. */
  private async limits(client: SyncClient): Promise<AccountLimits> {
    const cached = await accountLimitsItem.getValue();
    if (Date.now() - cached.fetchedAt < LIMITS_MAX_AGE_MS) return cached;
    return saveAccountLimits(await client.usage());
  }

  private historyApi(): HistoryApi {
    const firefox = this.browserName === 'firefox';
    return {
      getVisits: (d) => browser.history.getVisits(d),
      // Chrome rejects any property but `url` (and cannot backdate visits).
      addUrl: (d) => browser.history.addUrl(firefox ? d : { url: d.url }),
      deleteUrl: (d) => browser.history.deleteUrl(d),
    };
  }

  private bookmarksApi(): BookmarksApi {
    const firefox = this.browserName === 'firefox';
    return {
      getTree: () => browser.bookmarks.getTree() as Promise<BookmarkNode[]>,
      getChildren: (id) => browser.bookmarks.getChildren(id) as Promise<BookmarkNode[]>,
      // Chrome has no separators and rejects the `type` property.
      create: ({ type, ...rest }) =>
        // `type` is Firefox-only, so WXT's (Chrome-derived) types lack it.
        browser.bookmarks.create(
          (firefox && type ? { ...rest, type } : rest) as Parameters<typeof browser.bookmarks.create>[0],
        ) as Promise<BookmarkNode>,
      update: (id, changes) => browser.bookmarks.update(id, changes),
      move: (id, destination) => browser.bookmarks.move(id, destination),
      remove: (id) => browser.bookmarks.remove(id),
      removeTree: (id) => browser.bookmarks.removeTree(id),
    };
  }

  /**
   * `checkFirst`: ask the server which collections changed (one request), and
   * pull only those; the others only upload, if they have anything to upload.
   */
  private async syncCollections(
    only?: Set<string>,
    options: SyncOptions & { checkFirst?: boolean } = {},
  ): Promise<{ outcome: LastSync; usedState: boolean }> {
    let outcome: LastSync;
    let usedState = false;
    const freeLater: Array<{ free(): void }> = [];
    let token: string | undefined;
    try {
      const { account, key, client } = await this.account.requireUnlocked();
      token = account.deviceToken;
      const settings = await collectionSettingsItem.getValue();
      const limits = await this.limits(client);
      const engine = new SyncEngine(client, key, storageCursorStore(cursorsItem));
      // Collections the account's limits deny are left alone; what they hold stays on the server.
      const wanted = (name: string) => (!only || only.has(name)) && !limits.deniedCollections.includes(name);
      const collections = await this.buildCollections({ account, key, settings, limits, wanted, freeLater });
      usedState = await this.runCollections(engine, client, collections, limits, options);
      outcome = { at: Date.now() };
      // Large first uploads are split across syncs.
      if (settings.history && wanted('history') && (await this.historyStore.countDirty()) > 0) {
        this.schedule(2_000, 'history');
      }
    } catch (err) {
      const handled = await this.outcomeOfError(err, token, only);
      if (handled.done) return { outcome: handled.outcome, usedState };
      outcome = handled.outcome;
    } finally {
      freeLater.forEach((k) => k.free());
    }
    await lastSyncItem.setValue(outcome);
    return { outcome, usedState };
  }

  /** The collections this sync covers: enabled in the settings, allowed by the limits and the browser's permissions. */
  private async buildCollections(ctx: {
    account: AccountState;
    key: AccountKey;
    settings: CollectionSettings;
    limits: AccountLimits;
    wanted(name: string): boolean;
    /** Keys the collections hold, freed once the sync ends. */
    freeLater: Array<{ free(): void }>;
  }): Promise<Collection[]> {
    const { account, key, settings, limits, wanted, freeLater } = ctx;
    const collections: Collection[] = [];
    // With tabs off, the collection still syncs until this device's snapshot is deleted.
    if ((settings.tabs || (await lastTabsUploadItem.getValue()) !== null) && wanted('tabs')) {
      collections.push(
        new TabsCollection({
          deviceId: account.deviceId,
          deviceName: account.deviceName,
          browser: this.browserName,
          readTabs: () => browser.tabs.query({ windowType: 'normal' }) as Promise<RawTab[]>,
          shared: settings.tabs,
          lastUpload: lastTabsUploadItem,
        }),
      );
    }
    if (settings.history && wanted('history') && (await hasPermission('history'))) {
      await this.queueKey.ensure(key);
      const canSetVisitTime = this.browserName === 'firefox';
      const windowMs = historyWindowMs(limits.retentionDays, canSetVisitTime);
      const queueAll = () => this.historyTracker.importExisting((q) => browser.history.search(q), windowMs);
      if ((await historyImportedItem.getValue()) < windowMs) {
        await queueAll();
        await historyImportedItem.setValue(windowMs);
      }
      const historyKeys = key.collection('history');
      freeLater.push(historyKeys);
      collections.push(
        new HistoryCollection({
          history: this.historyApi(),
          store: this.historyStore,
          opener: await this.queueKey.opener(key),
          recordId: (url) => historyKeys.recordId(url),
          guard: this.historyGuard,
          canSetVisitTime,
          windowMs,
          queueAll,
        }),
      );
    }
    if (settings.bookmarks && wanted('bookmarks') && (await hasPermission('bookmarks'))) {
      const localKeys = key.collection(LOCAL_BOOKMARKS);
      freeLater.push(localKeys);
      collections.push(
        new BookmarksCollection({
          api: this.bookmarksApi(),
          store: createBookmarkStore(localKeys),
          flavor: this.browserName === 'firefox' ? 'firefox' : 'chrome',
        }),
      );
    }
    return collections;
  }

  /** Syncs each collection in turn; one failing must not stop the others. Throws the first failure that ends the sync or is left over. */
  private async runCollections(
    engine: SyncEngine,
    client: SyncClient,
    collections: Collection[],
    limits: AccountLimits,
    options: SyncOptions & { checkFirst?: boolean },
  ): Promise<boolean> {
    // A collection is unchanged if the server's last-modified time is the one
    // our cursor already has; the engine then uploads first, and pulls only on
    // a conflict or if its last pull didn't finish.
    let unchanged = (_name: string) => false;
    let usedState = false;
    if (options.checkFirst) {
      let collectionList: Array<{ name: string; last_modified: number }>;
      try {
        const state = await client.state();
        usedState = true;
        if ((await updateNoticeItem.getValue()) !== null) await updateNoticeItem.setValue(null);
        // Apply keys and device list immediately, before collections sync, so a
        // passphrase change made during the sync is never overwritten afterwards.
        await this.onState(state).catch((err: unknown) => console.warn('[ubs] state hook failed', err));
        collectionList = state.collections;
        // Detect backup-restore epoch changes for publish-only tabs without pulling it.
        if (state.epoch) {
          const prevEpoch = await tabsEpochItem.getValue();
          const cursors = await cursorsItem.getValue();
          const knownEpoch = prevEpoch ?? cursors.tabs?.epoch ?? null;
          if (knownEpoch !== null && knownEpoch !== state.epoch) {
            await lastTabsUploadItem.setValue(null);
          }
          if (prevEpoch !== state.epoch) {
            await tabsEpochItem.setValue(state.epoch);
          }
        }
      } catch (err) {
        // Older /v1 servers without GET /v1/state fall back to GET /v1/collections and prompt an update.
        if (err instanceof ApiError && err.status === 404) {
          await updateNoticeItem.setValue('server');
          collectionList = collections.length > 0 ? await client.collections() : [];
        } else {
          throw err;
        }
      }
      const server = new Map(collectionList.map((c) => [c.name, c.last_modified]));
      const cursors = await cursorsItem.getValue();
      unchanged = (name) => (server.get(name) ?? 0) === (cursors[name]?.lastModified ?? -1);
    }
    // One failing collection must not stop the others (e.g. history blocking bookmarks).
    let failure: unknown;
    for (const c of collections) {
      try {
        await engine.sync(c, {
          uploadFirst: options.uploadFirst || unchanged(c.name),
          stillWanted: () => stillSwitchedOn(c.name),
        });
      } catch (err) {
        if (isRevoked(err) || isMoved(err) || isMoving(err)) throw err;
        if (isCollectionDenied(err)) {
          // The limits changed since they were fetched: fetch them again next sync, which
          // then leaves this collection alone. Not a failure of the sync.
          await accountLimitsItem.setValue({ ...limits, fetchedAt: 0 });
          continue;
        }
        if (err instanceof Error && !(err instanceof ApiError)) err.message = `${c.name}: ${err.message}`;
        console.error('[ubs] collection sync failed', c.name, err);
        failure ??= err;
      }
    }
    if (failure) throw failure;
    return usedState;
  }

  /**
   * What a failed sync means: this device signed out, the account moved, or an outcome to record.
   * `done` means the outcome is final and nothing more is recorded.
   */
  private async outcomeOfError(
    err: unknown,
    token: string | undefined,
    only: Set<string> | undefined,
  ): Promise<{ done: boolean; outcome: LastSync }> {
    if (err instanceof NotUnlockedError) return { done: true, outcome: (await lastSyncItem.getValue()) ?? { at: 0 } };
    if (isRevoked(err)) {
      // This device was revoked from another device (or the account deleted).
      if (token) await this.account.revoked(token);
      return { done: true, outcome: { at: Date.now(), error: 'This device was signed out' } };
    }
    if (isMoved(err)) {
      // The account moved to another cell; once the token says so, everything syncs again.
      if (token) await this.account.moved(token, err.cell);
      return { done: true, outcome: (await lastSyncItem.getValue()) ?? { at: 0 } };
    }
    if (isMoving(err)) {
      // Writes are refused while the account is copied to another cell, which takes seconds.
      const outcome = await this.unreachable();
      for (const name of only ?? ['tabs', 'history', 'bookmarks']) this.schedule(MOVING_RETRY_MS, name);
      return { done: false, outcome };
    }
    if (isClientTooOld(err)) {
      await updateNoticeItem.setValue('client');
      return { done: false, outcome: { at: Date.now(), error: 'Update the extension to keep syncing' } };
    }
    if (isNetworkError(err)) return { done: false, outcome: await this.unreachable() };
    console.error('[ubs] sync failed', err);
    return { done: false, outcome: { at: Date.now(), error: err instanceof Error ? err.message : String(err) } };
  }
}

/** The next sync of `collection` reads it from the start. */
function forgetCursor(collection: string): Promise<void> {
  return forgetStoredCursor(cursorsItem, collection);
}

/** Whether a collection is still switched on, asked again when its turn comes: it may have been
 *  switched off, and its state forgotten, while the collections before it synced. Tabs are
 *  left to their own rule, since an upload may remain after sharing is switched off. */
async function stillSwitchedOn(name: string): Promise<boolean> {
  if (name !== 'history' && name !== 'bookmarks') return true;
  return (await collectionSettingsItem.getValue())[name];
}
