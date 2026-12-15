// A simulated browser profile for history sync tests.
import { EchoGuard, HISTORY_WINDOW_MS, HistoryCollection, HistoryTracker } from '@/collections/history';
import { createHistoryStore } from '@/lib/history-store';
import { HistoryQueueKey, type QueueKeyPair, type QueueOpener } from '@/lib/history-queue-key';
import { type RecordApi, SyncEngine } from '@/sync/engine';

import { FakeHistory } from './fake-history';
import { type TestDevice, memoryCursors, memoryItem } from './helpers';

/** A queue key of the device's own, as each browser profile has; ready before the first visit. */
export function queueKeyFor(device: TestDevice) {
  const key = new HistoryQueueKey(memoryItem<QueueKeyPair | null>(null));
  const ready = key.ensure(device.key);
  const opener = ready.then(() => key.opener(device.key));
  return {
    sealer: { seal: async (plain: Uint8Array) => (await ready, key.seal(plain)) },
    opener: { open: async (entry) => (await opener).open(entry) } satisfies QueueOpener,
  };
}

export interface ProfileOptions {
  api?: RecordApi;
  windowMs?: number;
  /** The extension's clock. */
  now?: () => number;
  /** The time the browser stamps on a visit added without one of its own. */
  stamp?: () => number;
}

/** A simulated browser profile: its own history, IndexedDB, cursors and engine. */
export function browserDevice(
  device: TestDevice,
  kind: 'firefox' | 'chrome',
  name: string,
  { api = device.client, windowMs = HISTORY_WINDOW_MS, now = Date.now, stamp = now }: ProfileOptions = {},
) {
  const history = new FakeHistory(kind === 'firefox', stamp);
  const queue = queueKeyFor(device);
  const store = createHistoryStore(`test-${name}-${crypto.randomUUID()}`, queue.sealer);
  const keys = device.key.collection('history');
  const cursors = memoryCursors();
  /** What lives in memory, made anew each time the extension starts. */
  const start = () => {
    const guard = new EchoGuard();
    const tracker = new HistoryTracker(store, guard);
    history.events = { onVisited: (item) => tracker.visited(item), onVisitRemoved: (r) => tracker.removed(r) };
    const engine = new SyncEngine(api, device.key, cursors, {}, `${name}-${crypto.randomUUID()}`);
    const collection = new HistoryCollection({
      history,
      store,
      opener: queue.opener,
      recordId: (url) => keys.recordId(url),
      guard,
      canSetVisitTime: kind === 'firefox',
      windowMs,
      queueAll: () => tracker.importExisting((q) => history.search(q), windowMs, now()),
      now,
    });
    return { tracker, engine, collection };
  };
  let running = start();
  return {
    history,
    store,
    /** Forgets what was in memory, as when the browser stops the extension and starts it again. */
    restart() {
      running = start();
    },
    get tracker() {
      return running.tracker;
    },
    get collection() {
      return running.collection;
    },
    async visit(url: string, time: number, title = url) {
      history.visit(url, time, title);
      return running.tracker.visited({ url, title });
    },
    /** The person deletes a page from the browser's history. */
    remove: (url: string) => history.deleteUrl({ url }),
    sync: () => running.engine.sync(running.collection),
    /** Syncs, and stops the extension for good at its next `call` to the
     *  browser, after the browser has carried it out or (`performed` false) before. */
    async stopDuringSync(call: 'addUrl' | 'deleteUrl', performed = true) {
      const real = history[call].bind(history) as (details: { url: string }) => Promise<void>;
      let stopped!: () => void;
      const reached = new Promise<void>((resolve) => (stopped = resolve));
      history[call] = async (details: { url: string }) => {
        if (performed) await real(details);
        stopped();
        await new Promise<never>(() => undefined);
      };
      void running.engine.sync(running.collection);
      await reached;
      Reflect.deleteProperty(history, call);
      running = start();
    },
    readUpTo: () => cursors.all.get('history')?.lastModified ?? 0,
  };
}
