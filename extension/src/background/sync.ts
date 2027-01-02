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
  lastFullSyncItem,
  lastTabsUploadItem,
  saveAccountLimits,
  tabsChainItem,
  tabsChangeRecordsItem,
  tabsEpochItem,
} from '@/lib/storage';
import {
  type AccountLimits,
  type AccountState,
  type LastSync,
  accountItem,
  accountLimitsItem,
  identityTagItem,
  lastSyncItem,
  updateNoticeItem,
} from '@/lib/page-state';
import {
  type Collection,
  type RecordApi,
  SyncEngine,
  type SyncOptions,
  forgetStoredCursor,
  storageCursorStore,
  whileNotSyncing,
} from '@/sync/engine';

import { Offers } from '@/sync/offers';
import { Together } from '@/sync/together';

import { type AccountManager, type BrowserName, NotUnlockedError } from './account';

const PERIODIC_ALARM = 'ubs-periodic-sync';
/**
 * The periodic sync catches what the push channel didn't: with it down, every 5 minutes. While it is
 * up, every 15: that is how soon a failed sync is tried again, and how soon device names, which the
 * server doesn't announce, reach the others. The alarm still fires every 5 minutes, and skips; a
 * minute's slack allows for late alarms.
 */
const FULL_SYNC_WHILE_PUSH_UP_MS = 14 * 60_000;
/** Being unreachable longer than this counts as a problem, not a blip. */
const OFFLINE_ERROR_AFTER_MS = 30 * 60_000;
const TAB_CHANGE_DEBOUNCE_MS = 5_000;
/**
 * Unread counts, timers and tickers change titles all day, and each upload costs as much as a real
 * change, so a title alone waits for the next one, or this long.
 */
const TAB_TITLE_DEBOUNCE_MS = 10 * 60_000;
/** A title this soon after a tab opened or went somewhere is the page's first, not a ticker. */
const PAGE_LOAD_MS = 60_000;
const PAGE_TITLE_DEBOUNCE_MS = 15_000;
/** A sync also takes changes due this soon after, rather than making them wait for their own. */
const TOGETHER_MS = 15_000;
/** How long a starting background waits for the push channel, whose `ready` syncs, before it syncs without. */
const START_SYNC_MS = 10_000;
const HISTORY_CHANGE_DEBOUNCE_MS = 15_000;
const BOOKMARK_CHANGE_DEBOUNCE_MS = 5_000;
/** The server's Retry-After while an account is copied to another cell. */
const MOVING_RETRY_MS = 5_000;
/** How long the account's limits are trusted before a sync asks for them again; a full sync always brings them. */
const LIMITS_MAX_AGE_MS = 2 * 60 * 60_000;

/** What `GET /v1/state` would answer, sent by the push channel of the device with this token. */
export interface BroughtState {
  token: string;
  state: StateResponse;
}

export interface SyncHooks {
  /** Runs immediately when `/v1/state` returns, before collections sync. */
  onState?: (state: StateResponse) => Promise<void>;
  /** Runs after every full sync, successful or not. `usedState` is true when `onState` already ran. */
  afterSync?: (usedState: boolean) => Promise<void>;
  /** Runs after every sync of only some collections, successful or not. */
  afterPartialSync?: () => Promise<void>;
  /** Whether the push channel is up, so the periodic sync can run less often. */
  pushConnected?: () => boolean;
  /** Whether background sync is paused (e.g. OS screen locked / sleeping). */
  paused?: () => boolean;
}

/** The server is from before the state this extension reads. */
class ServerTooOldError extends Error {
  constructor() {
    super('Your sync server is out of date. Update it to keep syncing');
  }
}

export class Syncer {
  private timer: ReturnType<typeof setTimeout> | undefined;
  private timerDue = Infinity;
  /** The collections waiting to sync, and when each is due. */
  private readonly pending = new Map<string, number>();
  private lastPageLoad = 0;
  /** Runs when the push channel did not come up after a start. */
  private startTimer: ReturnType<typeof setTimeout> | undefined;
  private onState: (state: StateResponse) => Promise<void> = async () => undefined;
  private afterSync: (usedState: boolean) => Promise<void> = async () => undefined;
  private afterPartialSync: () => Promise<void> = async () => undefined;
  private pushConnected: () => boolean = () => false;
  private paused: () => boolean = () => false;
  /** In-flight `syncAll` run, so concurrent triggers take turns and queue at most one follow-up. */
  private fullSyncRun: Promise<LastSync> | undefined;
  private fullSyncAgain = false;
  /** In-flight `syncSome` runs, so `flush()` waits for uploads already underway. */
  private readonly partialSyncRuns = new Set<Promise<LastSync>>();
  /** For the next full sync to use instead of asking. */
  private brought: BroughtState | undefined;
  /** What the push channel said other devices wrote. */
  readonly offers = new Offers();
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
    if (hooks.paused) this.paused = hooks.paused;
    void browser.alarms.get(PERIODIC_ALARM).then((existing) => {
      if (!existing) void browser.alarms.create(PERIODIC_ALARM, { periodInMinutes: 5 });
    });
    browser.alarms.onAlarm.addListener((alarm) => {
      // An alarm that woke the background comes while the sync of its start is still to run.
      if (alarm.name === PERIODIC_ALARM && this.startTimer === undefined) void this.periodicSync();
    });

    const tabsChanged = () => {
      this.lastPageLoad = Date.now();
      this.schedule(TAB_CHANGE_DEBOUNCE_MS, 'tabs');
    };
    browser.tabs.onCreated.addListener(tabsChanged);
    browser.tabs.onRemoved.addListener(tabsChanged);
    // Not every mobile browser has these.
    browser.tabs.onMoved?.addListener(tabsChanged);
    browser.tabs.onAttached?.addListener(tabsChanged);
    browser.tabs.onUpdated.addListener((_id, change) => {
      if (change.url !== undefined || change.pinned !== undefined) tabsChanged();
      else if (change.title !== undefined) {
        const loading = Date.now() - this.lastPageLoad < PAGE_LOAD_MS;
        this.schedule(loading ? PAGE_TITLE_DEBOUNCE_MS : TAB_TITLE_DEBOUNCE_MS, 'tabs');
      }
    });

    // History and bookmarks are optional permissions, so their APIs may not exist
    // yet; listen once they do (now, or when the user grants them later).
    this.watchBookmarks();
    this.watchHistory();
    browser.permissions.onAdded.addListener(() => {
      this.watchBookmarks();
      this.watchHistory();
    });
    this.waitForPush();
  }

  /** Falls back to an HTTP sync if the push channel doesn't come up in time. */
  waitForPush(): void {
    clearTimeout(this.startTimer);
    this.startTimer = setTimeout(() => {
      this.startTimer = undefined;
      if (!this.paused()) void this.syncAll();
    }, START_SYNC_MS);
  }

  /** The push channel did not come up: a start that waits for it syncs now. */
  pushFailed(): void {
    if (this.startTimer !== undefined && !this.paused()) void this.syncAll();
  }

  private async periodicSync(): Promise<void> {
    if (this.paused()) return;
    if (this.pushConnected()) {
      if (Date.now() - (await lastFullSyncItem.getValue()) < FULL_SYNC_WHILE_PUSH_UP_MS) return;
    }
    await this.syncAll();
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

  /** Runs debounced syncs and waits for any in-flight sync. For moments the browser may be about to stop. */
  async flush(): Promise<void> {
    await Promise.allSettled([this.runPending(Infinity, true), this.fullSyncRun, ...this.partialSyncRuns]);
  }

  /** Syncs `collection` after `ms`, unless due sooner. */
  private schedule(ms: number, collection: string): void {
    const due = Math.min(Date.now() + ms, this.pending.get(collection) ?? Infinity);
    this.pending.set(collection, due);
    this.arm();
  }

  /** Sets the timer for whichever waiting collection is due first. */
  private arm(): void {
    const next = Math.min(...this.pending.values());
    if (this.timer !== undefined && this.timerDue <= next) return;
    clearTimeout(this.timer);
    this.timer = undefined;
    if (next === Infinity) return;
    this.timerDue = next;
    this.timer = setTimeout(() => void this.runPending(Date.now() + TOGETHER_MS), Math.max(0, next - Date.now()));
  }

  /** Syncs the waiting collections due before `until`. */
  private runPending(until: number, force = false): Promise<LastSync | undefined> {
    clearTimeout(this.timer);
    this.timer = undefined;
    if (!force && this.paused()) return Promise.resolve(undefined);
    const names = [...this.pending].filter(([, due]) => due <= until).map(([name]) => name);
    for (const name of names) this.pending.delete(name);
    this.arm();
    // These changes are local, so an upload can go first.
    return names.length > 0 ? this.syncSome(names, { uploadFirst: true }) : Promise.resolve(undefined);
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
  syncAll(brought?: BroughtState): Promise<LastSync> {
    clearTimeout(this.startTimer);
    this.startTimer = undefined;
    if (brought) this.brought = brought;
    if (this.fullSyncRun) {
      this.fullSyncAgain = true;
      return this.fullSyncRun;
    }
    this.fullSyncRun = (async () => {
      let outcome: LastSync = { at: 0 };
      try {
        do {
          this.fullSyncAgain = false;
          await lastFullSyncItem.setValue(Date.now());
          const brought = this.brought;
          this.brought = undefined;
          const res = await this.syncCollections(undefined, { checkFirst: true, brought });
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
  syncSome(names: string[], options: SyncOptions = {}): Promise<LastSync> {
    const run = (async () => {
      const { outcome } = await this.syncCollections(new Set(names), options);
      await this.afterPartialSync().catch((err: unknown) => console.warn('[ubs] after-sync hook failed', err));
      return outcome;
    })();
    this.partialSyncRuns.add(run);
    void run.finally(() => this.partialSyncRuns.delete(run));
    return run;
  }

  /** The collections whose changes on other devices matter here. Tabs are only published; pages that show them ask. */
  async watched(): Promise<string[]> {
    const settings = await collectionSettingsItem.getValue();
    const names = ['history', 'bookmarks'] as const;
    const held = await Promise.all(names.map((name) => hasPermission(name)));
    return names.filter((name, i) => settings[name] && held[i]);
  }

  /** The account's limits, fetched again once they are old. */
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
    options: SyncOptions & { checkFirst?: boolean; brought?: BroughtState } = {},
  ): Promise<{ outcome: LastSync; usedState: boolean }> {
    let outcome: LastSync;
    let usedState = false;
    const previous = await lastSyncItem.getValue();
    const freeLater: Array<{ free(): void }> = [];
    let token: string | undefined;
    try {
      const { account, key, client } = await this.account.requireUnlocked();
      token = account.deviceToken;
      const settings = await collectionSettingsItem.getValue();
      // Nothing goes to a server that was too old, until it is updated.
      const server =
        options.checkFirst || (await updateNoticeItem.getValue()) === 'server'
          ? await this.readState(client, options.brought?.token === token ? options.brought.state : undefined)
          : undefined;
      usedState = server !== undefined;
      const limits = server ? await saveAccountLimits(server.usage) : await this.limits(client);
      const engineFor = (api: RecordApi) => new SyncEngine(api, key, storageCursorStore(cursorsItem));
      // Collections the account's limits deny are left alone; what they hold stays on the server.
      const wanted = (name: string) => (!only || only.has(name)) && !limits.deniedCollections.includes(name);
      const collections = await this.buildCollections({ account, key, settings, limits, wanted, freeLater });
      const uploaded = await this.runCollections(client, engineFor, collections, limits, options, server?.collections);
      outcome = { at: Date.now(), uploadedAt: uploaded > 0 ? Date.now() : previous?.uploadedAt };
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
    wanted: (name: string) => boolean;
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
          chain: tabsChainItem,
          changeRecords: tabsChangeRecordsItem,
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

  /** Asks the server what changed, and passes on the keys, devices and commands that come with the answer. */
  private async readState(client: SyncClient, brought: StateResponse | undefined): Promise<StateResponse> {
    let state: StateResponse;
    try {
      state = brought ?? (await client.state(await identityTagItem.getValue()));
    } catch (err) {
      if (err instanceof ApiError && err.status === 404) throw new ServerTooOldError();
      throw err;
    }
    // Before 0.3 the answer was another.
    if (!state.usage) throw new ServerTooOldError();
    if ((await updateNoticeItem.getValue()) !== null) await updateNoticeItem.setValue(null);
    // Apply keys and device list immediately, before collections sync, so a
    // passphrase change made during the sync is never overwritten afterwards.
    await this.onState(state).catch((err: unknown) => console.warn('[ubs] state hook failed', err));
    // Tabs are only published, so a restored server shows here and not in a pull.
    const known = (await tabsEpochItem.getValue()) ?? (await cursorsItem.getValue()).tabs?.epoch;
    if (known !== undefined && known !== state.epoch) await lastTabsUploadItem.setValue(null);
    if (known !== state.epoch || (await tabsEpochItem.getValue()) === null) await tabsEpochItem.setValue(state.epoch);
    return state;
  }

  /**
   * Syncs the collections in turn, or local changes at the same time, so that they go up in one
   * request. One failing must not stop the others. Throws the first failure that ends the sync or
   * is left over. Returns how many records went up.
   */
  private async runCollections(
    client: SyncClient,
    engineFor: (api: RecordApi) => SyncEngine,
    collections: Collection[],
    limits: AccountLimits,
    options: SyncOptions,
    server?: StateResponse['collections'],
  ): Promise<number> {
    // A collection is unchanged if the server's last-modified time is the one
    // our cursor already has; the engine then uploads first, and pulls only on
    // a conflict or if its last pull didn't finish.
    const modified = new Map(server?.map((c) => [c.name, c.last_modified]));
    const cursors = await cursorsItem.getValue();
    const unchanged = (name: string) =>
      server !== undefined && (modified.get(name) ?? 0) === (cursors[name]?.lastModified ?? -1);
    let uploaded = 0;
    const run = async (engine: SyncEngine, c: Collection) => {
      let offered = this.offers.take(c.name);
      // News that is behind the server's state isn't all there is to read.
      if (offered && server && offered.page.last_modified < (modified.get(c.name) ?? 0)) offered = null;
      try {
        const result = await engine.sync(c, {
          offered,
          uploadFirst: options.uploadFirst || unchanged(c.name),
          stillWanted: () => stillSwitchedOn(c.name),
        });
        uploaded += result.uploaded;
      } catch (err) {
        // Whichever sync comes next has to pull.
        if (offered !== undefined) this.offers.announced(c.name);
        throw err;
      }
    };
    let failure: unknown;
    const failed = async (c: Collection, err: unknown) => {
      if (err === failure) return; // uploads that went together fail together
      if (isRevoked(err) || isMoved(err) || isMoving(err)) throw err;
      if (isCollectionDenied(err)) {
        // The limits changed since they were fetched: fetch them again next sync, which
        // then leaves this collection alone. Not a failure of the sync.
        await accountLimitsItem.setValue({ ...limits, fetchedAt: 0 });
        return;
      }
      if (err instanceof Error && !(err instanceof ApiError)) err.message = `${c.name}: ${err.message}`;
      console.error('[ubs] collection sync failed', c.name, err);
      failure ??= err;
    };
    if (options.uploadFirst && collections.length > 1) {
      const together = new Together(client, collections.length);
      const engine = engineFor(together);
      const runs = collections.map((c) => run(engine, c).finally(() => together.finished()));
      const results = await Promise.allSettled(runs);
      for (const [i, r] of results.entries()) if (r.status === 'rejected') await failed(collections[i]!, r.reason);
    } else {
      const engine = engineFor(client);
      for (const c of collections) await run(engine, c).catch((err: unknown) => failed(c, err));
    }
    if (failure) throw failure;
    return uploaded;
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
    if (err instanceof ServerTooOldError) {
      await updateNoticeItem.setValue('server');
      return { done: false, outcome: { at: Date.now(), error: err.message } };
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
