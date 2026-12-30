// When the OS screen is locked (e.g. a MacBook with the lid closed waking briefly for Dark Wake),
// the extension must not keep the push channel open or run periodic syncs — otherwise it keeps
// hitting the server and bumping `last_seen`. Pending changes made right before locking still
// flush, and unlocking reconnects and catches up.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { fakeBrowser } from 'wxt/testing/fake-browser';

import { Controller } from '@/background/controller';
import { PushChannel } from '@/background/push';
import { accountItem } from '@/lib/page-state';
import { collectionSettingsItem, lastFullSyncItem } from '@/lib/storage';
import { sendTab } from '@/sync/commands';

import { PASSPHRASE, addDevice, serverUrl, uniqueLogin } from './helpers';

type IdleState = 'active' | 'idle' | 'locked';

const fake = fakeBrowser as unknown as Record<string, unknown>;
const tabs = fakeBrowser.tabs as unknown as Record<string, unknown>;
const ABSENT = ['idle', 'bookmarks', 'history', 'contextMenus'] as const;
const saved = Object.fromEntries(ABSENT.map((name) => [name, fake[name]]));
const savedTabEvents = { onMoved: tabs.onMoved, onAttached: tabs.onAttached };
const stops: Array<() => void> = [];

/** Fake `browser.idle` that lets tests drive `queryState` and `onStateChanged`. */
function installFakeIdle(initial: IdleState = 'active') {
  let state: IdleState = initial;
  const listeners = new Set<(s: IdleState) => void>();
  fake.idle = {
    setDetectionInterval: vi.fn(),
    queryState: vi.fn(async () => state),
    onStateChanged: {
      addListener: (fn: (s: IdleState) => void) => listeners.add(fn),
      removeListener: (fn: (s: IdleState) => void) => listeners.delete(fn),
      hasListener: (fn: (s: IdleState) => void) => listeners.has(fn),
    },
  };
  return {
    set(next: IdleState) {
      state = next;
      for (const fn of listeners) fn(next);
    },
  };
}

/** Counts every HTTP request, tunneled push request, and new WebSocket connection. */
function countTraffic(): () => string[] {
  const seen: string[] = [];
  const request = PushChannel.prototype.request;
  vi.spyOn(PushChannel.prototype, 'request').mockImplementation(function (this: PushChannel, r) {
    seen.push(`ws ${r.method} ${r.path.replace(/\?.*/, '')}`);
    return request.call(this, r);
  });
  const start = PushChannel.prototype.start;
  vi.spyOn(PushChannel.prototype, 'start').mockImplementation(function (this: PushChannel) {
    seen.push('ws connect');
    return start.call(this);
  });
  const realFetch = globalThis.fetch;
  vi.spyOn(globalThis, 'fetch').mockImplementation((input, init) => {
    const url = new URL(input instanceof Request ? input.url : String(input));
    seen.push(`${(input instanceof Request ? input.method : init?.method) ?? 'GET'} ${url.pathname}`);
    return realFetch(input, init);
  });
  return () => seen.splice(0);
}

async function quiet(traffic: () => string[], ms = 350): Promise<string[]> {
  const all = traffic();
  for (;;) {
    await new Promise((r) => setTimeout(r, ms));
    const more = traffic();
    if (more.length === 0) return all;
    all.push(...more);
  }
}

async function waitFor(check: () => boolean | Promise<boolean>, timeoutMs = 4_000): Promise<void> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (await check()) return;
    await new Promise((r) => setTimeout(r, 25));
  }
  throw new Error('timed out waiting for condition');
}

function makeController(): Controller {
  const c = new Controller('chrome');
  stops.push(() => (c as unknown as { push?: { stop(): void } }).push?.stop());
  return c;
}

function pushOf(c: Controller): PushChannel | undefined {
  return (c as unknown as { push?: PushChannel }).push;
}

async function signedIn() {
  const login = uniqueLogin();
  const first = makeController();
  await first.account.signup({ serverUrl: serverUrl(), login, passphrase: PASSPHRASE, deviceName: 'MacBook' });
  await collectionSettingsItem.setValue({ tabs: true, history: false, bookmarks: false });
  await (first as unknown as { syncer: { syncAll(): Promise<unknown> } }).syncer.syncAll();
  return { login, deviceId: (await accountItem.getValue())!.deviceId };
}

describe('while the screen is locked (sleep / lid closed)', () => {
  beforeEach(() => {
    for (const name of ABSENT) delete fake[name];
    delete tabs.onMoved;
    delete tabs.onAttached;
    vi.spyOn(fakeBrowser.tabs, 'query').mockResolvedValue([
      { windowId: 1, index: 0, url: 'https://a.example/', pinned: false, incognito: false },
    ] as never);
    for (const event of [fakeBrowser.permissions.onAdded, fakeBrowser.permissions.onRemoved]) {
      vi.spyOn(event, 'addListener').mockImplementation(() => undefined);
    }
  });

  afterEach(() => {
    for (const stop of stops.splice(0)) stop();
    Object.assign(fake, saved);
    Object.assign(tabs, savedTabEvents);
    vi.restoreAllMocks();
  });

  it('stops push and skips periodic syncs while locked, then catches up on unlock', async () => {
    const idle = installFakeIdle('active');
    const onlineListeners: Array<() => void> = [];
    const savedAddEventListener = globalThis.addEventListener;
    (globalThis as unknown as { addEventListener?: (type: string, fn: () => void) => void }).addEventListener = (
      type,
      fn,
    ) => {
      if (type === 'online') onlineListeners.push(fn);
    };
    try {
      const { login, deviceId } = await signedIn();
      const other = await addDevice({ login });

      const c = makeController();
      c.start();
      await waitFor(() => pushOf(c)?.connected === true);

      const traffic = countTraffic();
      await quiet(traffic);

      // Lid closes / screen locks.
      idle.set('locked');
      await waitFor(() => !pushOf(c)?.connected);
      traffic(); // clear any close traffic

      // Periodic alarm fires after 15+ minutes while locked, plus online & focus blips (Dark Wake).
      await lastFullSyncItem.setValue(Date.now() - 20 * 60_000);
      await fakeBrowser.alarms.onAlarm.trigger({ name: 'ubs-periodic-sync', scheduledTime: Date.now() } as never);
      for (const fn of onlineListeners) fn();
      await fakeBrowser.windows.onFocusChanged.trigger(1);

      // Another device sends a tab while this MacBook is asleep.
      await sendTab(other.client, other.key, { deviceId: other.deviceId, deviceName: 'Phone' }, deviceId, {
        url: 'https://example.com/after-wake',
        title: 'After wake',
      });
      traffic(); // ignore the other device's sendTab fetch

      await fakeBrowser.alarms.onAlarm.trigger({ name: 'ubs-periodic-sync', scheduledTime: Date.now() } as never);
      expect(await quiet(traffic)).toEqual([]);

      // User opens the MacBook and unlocks it: push reconnects and opens the waiting tab.
      idle.set('active');
      await waitFor(() => pushOf(c)?.connected === true);
      await waitFor(async () => {
        const open = await fakeBrowser.tabs.query({ url: 'https://example.com/after-wake' });
        return open.length === 1;
      });
    } finally {
      (globalThis as unknown as { addEventListener?: typeof savedAddEventListener }).addEventListener =
        savedAddEventListener;
    }
  });

  it('does not connect push or sync when the background starts while already locked (Dark Wake)', async () => {
    const idle = installFakeIdle('locked');
    await signedIn();
    await lastFullSyncItem.setValue(Date.now() - 20 * 60_000);

    const traffic = countTraffic();
    const c = makeController();
    c.start();
    await fakeBrowser.alarms.onAlarm.trigger({ name: 'ubs-periodic-sync', scheduledTime: Date.now() } as never);

    expect(await quiet(traffic)).toEqual([]);
    expect(pushOf(c)).toBeUndefined();

    // Once unlocked, it connects push normally.
    idle.set('active');
    await waitFor(() => pushOf(c)?.connected === true);
  });

  it('flushes pending and in-flight local tab uploads on lock, then stops push', async () => {
    const idle = installFakeIdle('active');
    await signedIn();

    const c = makeController();
    c.start();
    await waitFor(() => pushOf(c)?.connected === true);

    const traffic = countTraffic();
    await quiet(traffic);

    // Case 1: lock before the 5 s debounce fires.
    vi.spyOn(fakeBrowser.tabs, 'query').mockResolvedValue([
      { windowId: 1, index: 0, url: 'https://a.example/', pinned: false, incognito: false },
      { windowId: 1, index: 1, url: 'https://before-sleep.example/', pinned: false, incognito: false },
    ] as never);
    await fakeBrowser.tabs.onCreated.trigger({ id: 2, url: 'https://before-sleep.example/' } as never);

    idle.set('locked');
    await waitFor(() => pushOf(c) === undefined);
    const flushed = await quiet(traffic);
    expect(flushed.some((r) => r.includes('POST /v1/collections/tabs'))).toBe(true);

    // Case 2: lock while a partial upload is already in flight — push stays open until it finishes.
    idle.set('active');
    await waitFor(() => pushOf(c)?.connected === true);
    await quiet(traffic);

    let releaseUpload!: () => void;
    const channel = pushOf(c)!;
    const origRequest = channel.request.bind(channel);
    const uploadStarted = new Promise<void>((resolve) => {
      channel.request = (r) => {
        if (r.method === 'POST' && r.path.startsWith('/v1/collections/tabs')) {
          resolve();
          return new Promise((res, rej) => {
            releaseUpload = () => origRequest(r).then(res, rej);
          });
        }
        return origRequest(r);
      };
    });

    vi.spyOn(fakeBrowser.tabs, 'query').mockResolvedValue([
      { windowId: 1, index: 0, url: 'https://a.example/', pinned: false, incognito: false },
      { windowId: 1, index: 1, url: 'https://in-flight.example/', pinned: false, incognito: false },
    ] as never);
    const upload = (c as unknown as { syncer: { syncSome(n: string[], o: object): Promise<unknown> } }).syncer.syncSome(
      ['tabs'],
      { uploadFirst: true },
    );
    await uploadStarted;

    idle.set('locked');
    await new Promise((r) => setTimeout(r, 50));
    expect(pushOf(c)?.connected).toBe(true); // not cut off mid-upload

    releaseUpload();
    const outcome = (await upload) as { uploadedAt?: number; error?: string; offline?: boolean };
    expect(outcome.uploadedAt).toBeTypeOf('number');
    expect(outcome.error).toBeUndefined();
    expect(outcome.offline).toBeUndefined();
    await waitFor(() => pushOf(c) === undefined);

    // Once locked, further periodic alarms stay silent.
    traffic();
    await lastFullSyncItem.setValue(Date.now() - 20 * 60_000);
    await fakeBrowser.alarms.onAlarm.trigger({ name: 'ubs-periodic-sync', scheduledTime: Date.now() } as never);
    expect(await quiet(traffic)).toEqual([]);
  });

  it('keeps push running while idle (unlocked screen) so sent tabs still arrive', async () => {
    const idle = installFakeIdle('active');
    const { login, deviceId } = await signedIn();
    const other = await addDevice({ login });

    const c = makeController();
    c.start();
    await waitFor(() => pushOf(c)?.connected === true);

    idle.set('idle');
    expect(pushOf(c)?.connected).toBe(true);

    await sendTab(other.client, other.key, { deviceId: other.deviceId, deviceName: 'Phone' }, deviceId, {
      url: 'https://example.com/while-idle',
      title: 'While idle',
    });
    await waitFor(async () => {
      const open = await fakeBrowser.tabs.query({ url: 'https://example.com/while-idle' });
      return open.length === 1;
    });
  });
});
