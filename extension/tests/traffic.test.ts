// What the background asks the server for, counted at `fetch` and `WebSocket`: a real controller
// against the real server. None of these requests may come back unnoticed.
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { fakeBrowser } from 'wxt/testing/fake-browser';

import type { Command, StateResponse } from '@/api/client';
import type { AccountManager } from '@/background/account';
import { Controller } from '@/background/controller';
import { PushChannel } from '@/background/push';
import type { Syncer } from '@/background/sync';
import { encodeJson, toBase64 } from '@/lib/bytes';
import { openDevices } from '@/lib/device-meta';
import { idbHistoryStore } from '@/lib/history-store';
import { type LastSync, accountItem, devicesItem, receiveFilesItem } from '@/lib/page-state';
import { collectionSettingsItem, lastFullSyncItem } from '@/lib/storage';
import { sendTab } from '@/sync/commands';

import { PASSPHRASE, addDevice, serverUrl, uniqueLogin } from './helpers';

const fake = fakeBrowser as unknown as Record<string, unknown>;
const tabs = fakeBrowser.tabs as unknown as Record<string, unknown>;
/** Not implemented by the fake browser, and optional in the code. */
const ABSENT = ['idle', 'bookmarks', 'history', 'contextMenus'] as const;
const saved = Object.fromEntries(ABSENT.map((name) => [name, fake[name]]));
const savedTabEvents = { onMoved: tabs.onMoved, onAttached: tabs.onAttached };
const stops: Array<() => void> = [];

/** Requests made since the last call, as "GET /v1/state": over HTTP, and on the push channel as "ws GET /v1/state". */
function countRequests(): () => string[] {
  const seen: string[] = [];
  const request = PushChannel.prototype.request;
  vi.spyOn(PushChannel.prototype, 'request').mockImplementation(function (this: PushChannel, r) {
    seen.push(`ws ${r.method} ${r.path.replace(/\?.*/, '')}`);
    return request.call(this, r);
  });
  const real = globalThis.fetch;
  vi.spyOn(globalThis, 'fetch').mockImplementation((input, init) => {
    const url = new URL(input instanceof Request ? input.url : String(input));
    seen.push(`${(input instanceof Request ? input.method : init?.method) ?? 'GET'} ${url.pathname}`);
    return real(input, init);
  });
  return () => seen.splice(0);
}

/** Waits until nothing has been requested for `ms`. */
async function quiet(requests: () => string[], ms = 400): Promise<string[]> {
  const all = requests();
  for (;;) {
    await new Promise((r) => setTimeout(r, ms));
    const more = requests();
    if (more.length === 0) return all;
    all.push(...more);
  }
}

/** Where `onReady(ws, state)` can be watched. */
const PushHandlersOf = () =>
  PushChannel.prototype as unknown as { onReady(ws: WebSocket, state?: StateResponse): void };

function controller(): Controller {
  const c = new Controller('firefox');
  stops.push(() => (c as unknown as { push?: { stop(): void } }).push?.stop());
  return c;
}

/** A signed-in browser with nothing left to sync, about to start its background again. */
async function signedIn() {
  const login = uniqueLogin();
  const first = controller();
  await first.account.signup({ serverUrl: serverUrl(), login, passphrase: PASSPHRASE, deviceName: 'Browser' });
  await collectionSettingsItem.setValue({ tabs: true, history: false, bookmarks: false });
  await (first as unknown as { syncer: { syncAll(): Promise<unknown> } }).syncer.syncAll();
  return { login, deviceId: (await accountItem.getValue())!.deviceId };
}

describe('requests', () => {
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

  it('a start of the background, woken by its alarm, asks for nothing: the channel brings the state', async () => {
    await signedIn();
    const requests = countRequests();
    controller().start();
    await fakeBrowser.alarms.onAlarm.trigger({ name: 'ubs-periodic-sync', scheduledTime: Date.now() } as never);
    expect(await quiet(requests)).toEqual([]);
  });

  it('the keys and device list come along only when they changed', async () => {
    const { login } = await signedIn();
    const channel = PushChannel.prototype as unknown as { onReady(ws: WebSocket, state?: StateResponse): void };
    const brought = vi.spyOn(channel, 'onReady');
    const requests = countRequests();
    const start = async () => {
      const c = controller();
      c.start();
      await vi.waitFor(() => expect(brought).toHaveBeenCalled(), 5_000);
      const made = await quiet(requests);
      const state = brought.mock.calls.splice(0)[0]![1]!;
      (c as unknown as { push: PushChannel }).push.stop();
      return { identity: state.identity, made };
    };
    const known = async () => (await devicesItem.getValue()).length;

    expect((await start()).identity).toBeTruthy();
    expect((await start()).identity).toBeUndefined();
    const other = await addDevice({ login });
    expect((await start()).identity).toBeTruthy();
    expect(await known()).toBe(2);
    expect((await start()).identity).toBeUndefined();
    expect(await known()).toBe(2);

    // The setting couldn't be published, so the next state does it though nothing changed there.
    await receiveFilesItem.setValue(true);
    expect((await start()).made).toContainEqual(expect.stringMatching('^ws PATCH /v1/devices/'));
    const self = (await other.client.devices()).find((d) => !d.current)!;
    expect(openDevices(other.key, [self])[0]!.receivesFiles).toBe(true);
  });

  it('the open tabs view asks for the tabs and the state, which has the device list', async () => {
    await signedIn();
    const requests = countRequests();
    const c = controller();
    c.start();
    await quiet(requests);
    await c.handlers().browseTabs({ type: 'browseTabs' });
    expect((await quiet(requests)).sort()).toEqual(['ws GET /v1/collections/tabs', 'ws GET /v1/state']);
  });

  it('a tab that was waiting is opened from the state, without fetching commands', async () => {
    const { login, deviceId } = await signedIn();
    const other = await addDevice({ login });
    await sendTab(other.client, other.key, { deviceId: other.deviceId, deviceName: 'Other' }, deviceId, {
      url: 'https://example.com/waiting',
      title: 'Waiting',
    });
    vi.mocked(fakeBrowser.tabs.query).mockRestore();
    const requests = countRequests();
    controller().start();
    const made = await quiet(requests);
    expect(await fakeBrowser.tabs.query({ url: 'https://example.com/waiting' })).toHaveLength(1);
    // The receipt, and the acknowledgement.
    expect(made).toEqual([
      `ws POST /v1/devices/${other.deviceId}/commands`,
      expect.stringMatching('^ws DELETE /v1/commands/'),
    ]);
    expect(await other.client.commands()).toHaveLength(1);
  });

  it('a change is uploaded on the push channel, and over HTTP while it is down', async () => {
    const { login } = await signedIn();
    const other = await addDevice({ login });
    const c = controller();
    c.start();
    const requests = countRequests();
    await quiet(requests);
    const open = (url: string) =>
      vi
        .mocked(fakeBrowser.tabs.query)
        .mockResolvedValue([{ windowId: 1, index: 0, url, pinned: false, incognito: false }] as never);
    const { syncer, push } = c as unknown as {
      syncer: { syncSome(names: string[], o: object): Promise<{ error?: string }> };
      push: PushChannel;
    };
    const uploaded = async () => (await other.client.getRecords('tabs', {})).last_modified;
    const before = await uploaded();
    requests();
    open('https://b.example/');
    expect((await syncer.syncSome(['tabs'], { uploadFirst: true })).error).toBeUndefined();
    expect(requests()).toEqual(['ws POST /v1/collections/tabs']);
    const after = await uploaded();
    expect(after).toBeGreaterThan(before);

    push.stop();
    requests();
    open('https://c.example/');
    expect((await syncer.syncSome(['tabs'], { uploadFirst: true })).error).toBeUndefined();
    expect(requests()).toEqual(['POST /v1/collections/tabs']);
    expect(await uploaded()).toBeGreaterThan(after);
  });

  it('a small change on another device is applied without a request', async () => {
    const { login } = await signedIn();
    const added = vi.fn(async () => undefined);
    let visited: ((item: object) => void) | undefined;
    const event = { addListener: () => undefined };
    fake.history = {
      onVisited: { addListener: (f: typeof visited) => (visited = f) },
      onVisitRemoved: event,
      search: async () => [],
      getVisits: async () => [{ visitTime: Date.now() }],
      addUrl: added,
      deleteUrl: async () => undefined,
    };
    vi.spyOn(fakeBrowser.permissions, 'contains').mockResolvedValue(true as never);
    await collectionSettingsItem.setValue({ tabs: true, history: true, bookmarks: false });
    const other = await addDevice({ login });
    const keys = other.key.collection('history');
    const visit = (url: string) => {
      const id = keys.recordId(url);
      const data = { url, title: '', visits: [Date.now()] };
      return { id, schema: 1, deleted: false, payload: keys.encrypt(id, 1, encodeJson(data)), ttl_secs: null };
    };
    await other.client.uploadRecords('history', [visit('https://first.example/')]);
    const requests = countRequests();
    const c = controller();
    c.start();
    await quiet(requests);
    expect(added).toHaveBeenCalledTimes(1);

    await other.client.uploadRecords('history', [visit('https://second.example/')]);
    requests();
    await vi.waitFor(() => expect(added).toHaveBeenCalledTimes(2), 5_000);
    expect(await quiet(requests)).toEqual([]);

    // A page visited here: one request for the tabs and the history.
    const url = 'https://visited.example/';
    await (visited as unknown as (item: object) => void)({ id: '1', url, title: 'Visited', lastVisitTime: Date.now() });
    vi.mocked(fakeBrowser.tabs.query).mockResolvedValue([
      { windowId: 1, index: 0, url, pinned: false, incognito: false },
    ] as never);
    await vi.waitFor(async () => expect(await idbHistoryStore.countDirty()).toBe(1));
    const { syncer } = c as unknown as { syncer: { syncSome(names: string[], o: object): Promise<LastSync> } };
    const sent = vi.spyOn(WebSocket.prototype, 'send');
    expect((await syncer.syncSome(['tabs', 'history'], { uploadFirst: true })).error).toBeUndefined();
    expect(requests()).toEqual(['ws POST /v1/collections']);
    // Two encrypted records of 297 bytes, their IDs and the names of the fields.
    expect(sent).toHaveBeenCalledOnce();
    expect((sent.mock.calls[0]![0] as Uint8Array).length).toBeLessThan(2 * 297 + 280);

    // Tabs aren't read until someone looks at them: not even the news of them comes.
    const heard = vi.spyOn(PushChannel.prototype as unknown as { onMessage(): void }, 'onMessage');
    await other.client.uploadRecords('tabs', [{ ...visit('https://t.example/'), id: other.deviceId }]);
    requests();
    expect(await quiet(requests, 1_500)).toEqual([]);
    expect(heard).not.toHaveBeenCalled();
    keys.free();
  });

  it('a full sync reads everything, also when older news waits to be applied', async () => {
    const { login } = await signedIn();
    const added = vi.fn(async (_: { url: string }) => undefined);
    const event = { addListener: () => undefined };
    fake.history = {
      onVisited: event,
      onVisitRemoved: event,
      search: async () => [],
      getVisits: async () => [{ visitTime: Date.now() }],
      addUrl: added,
      deleteUrl: async () => undefined,
    };
    vi.spyOn(fakeBrowser.permissions, 'contains').mockResolvedValue(true as never);
    await collectionSettingsItem.setValue({ tabs: true, history: true, bookmarks: false });
    const other = await addDevice({ login });
    const keys = other.key.collection('history');
    const visit = async (url: string) => {
      const id = keys.recordId(url);
      const payload = keys.encrypt(id, 1, encodeJson({ url, title: '', visits: [Date.now()] }));
      return other.client.uploadRecords('history', [{ id, schema: 1, deleted: false, payload, ttl_secs: null }]);
    };
    const { syncer } = controller() as unknown as { syncer: Syncer };
    const { modified: since } = await visit('https://zero.example/');
    await syncer.syncAll();
    added.mockClear();

    // The news of the first arrived; that of the second got lost, and a full sync makes up for it.
    await visit('https://one.example/');
    syncer.offers.add({ collection: 'history', since, page: await other.client.getRecords('history', { since }) });
    await visit('https://two.example/');
    expect((await syncer.syncAll()).error).toBeUndefined();
    expect(added.mock.calls.map(([d]) => d.url).sort()).toEqual(['https://one.example/', 'https://two.example/']);
    keys.free();
  });

  it('while the channel is up, asks for the state every 15 minutes', async () => {
    await signedIn();
    const requests = countRequests();
    controller().start();
    await quiet(requests);
    const alarm = async (minutesAgo: number) => {
      await lastFullSyncItem.setValue(Date.now() - minutesAgo * 60_000);
      await fakeBrowser.alarms.onAlarm.trigger({ name: 'ubs-periodic-sync', scheduledTime: Date.now() } as never);
      return quiet(requests);
    };
    expect(await alarm(10)).toEqual([]);
    expect(await alarm(15)).toEqual(['ws GET /v1/state']);
  });

  it('a start syncs at once over HTTP where WebSockets are blocked', async () => {
    await signedIn();
    const requests = countRequests();
    const connect = PushChannel.prototype as unknown as { connect(): void };
    const original = connect.connect;
    vi.spyOn(connect, 'connect').mockImplementation(function (this: unknown) {
      const channel = this as { WS: unknown };
      channel.WS = class {
        static OPEN = 1;
        onclose?: (e: { code: number }) => void;
        constructor() {
          setTimeout(() => this.onclose?.({ code: 1006 }), 10);
        }
        close() {}
      };
      original.call(this as PushChannel);
    });
    controller().start();
    await vi.waitFor(() => expect(requests()).toContain('GET /v1/state'), 2_000);
  });

  it('commands that could not be fetched are asked for by the next run', async () => {
    const { login, deviceId } = await signedIn();
    const other = await addDevice({ login });
    const from = { deviceId: other.deviceId, deviceName: 'Other' };
    await sendTab(other.client, other.key, from, deviceId, { url: 'https://example.com/late', title: 'Sent' });
    vi.mocked(fakeBrowser.tabs.query).mockRestore();
    const c = controller() as unknown as { askForCommands: boolean; processCommands(): Promise<void> };
    c.askForCommands = true;
    vi.spyOn(globalThis, 'fetch').mockRejectedValueOnce(new TypeError('Failed to fetch'));
    await c.processCommands();
    await c.processCommands();
    expect(await fakeBrowser.tabs.query({ url: 'https://example.com/late' })).toHaveLength(1);
  });

  it('a tab sent to a running browser opens without fetching it', async () => {
    const { login, deviceId } = await signedIn();
    const other = await addDevice({ login });
    const requests = countRequests();
    controller().start();
    await quiet(requests);
    vi.mocked(fakeBrowser.tabs.query).mockRestore();
    const from = { deviceId: other.deviceId, deviceName: 'Other' };
    const send = (url: string) => sendTab(other.client, other.key, from, deviceId, { url, title: 'Sent' });
    await Promise.all([send('https://example.com/one'), send('https://example.com/two')]);
    const opened = async (url: string) => expect(await fakeBrowser.tabs.query({ url })).toHaveLength(1);
    await vi.waitFor(() => opened('https://example.com/one').then(() => opened('https://example.com/two')), 5_000);
    const made: string[] = [];
    await vi.waitFor(() => {
      made.push(...requests());
      expect(made.filter((r) => r.startsWith('ws DELETE'))).toHaveLength(2);
    }, 5_000);
    made.push(...(await quiet(requests)));
    expect(made.filter((r) => r.startsWith('ws GET'))).toEqual([]);
  });

  it('two tabs that arrive together are handled without asking for more', async () => {
    const { login, deviceId } = await signedIn();
    const other = await addDevice({ login });
    const c = controller() as unknown as {
      account: AccountManager;
      hold(commands: Command[]): void;
      processCommands(): Promise<void>;
    };
    vi.mocked(fakeBrowser.tabs.query).mockRestore();
    const from = { deviceId: other.deviceId, deviceName: 'Other' };
    for (const n of [1, 2]) {
      await sendTab(other.client, other.key, from, deviceId, { url: `https://example.com/t${n}`, title: 'Sent' });
    }
    const { client } = await c.account.requireUnlocked();
    const [first, second] = await client.commands();
    const requests = countRequests();
    c.hold([first!]);
    void c.processCommands();
    c.hold([second!]);
    await c.processCommands();
    expect(requests().filter((r) => r.includes('GET'))).toEqual([]);
    for (const n of [1, 2]) expect(await fakeBrowser.tabs.query({ url: `https://example.com/t${n}` })).toHaveLength(1);
    expect(await client.commands()).toEqual([]);
  });

  it('a tab whose news overtakes an older state answer is still opened', async () => {
    const { login, deviceId } = await signedIn();
    const other = await addDevice({ login });
    const c = controller() as unknown as {
      account: AccountManager;
      syncer: { syncAll(brought: object): Promise<unknown> };
      hold(commands: Command[]): void;
      start(): void;
    };
    // Not connected, so only what is handed over below arrives.
    vi.spyOn(PushChannel.prototype, 'start').mockImplementation(() => undefined);
    c.start();
    vi.mocked(fakeBrowser.tabs.query).mockRestore();
    const { client } = await c.account.requireUnlocked();
    const state = await client.state();
    const from = { deviceId: other.deviceId, deviceName: 'Other' };
    await sendTab(other.client, other.key, from, deviceId, { url: 'https://example.com/late', title: 'Late' });
    c.hold(await client.commands());
    await c.syncer.syncAll({ token: (await accountItem.getValue())!.deviceToken, state });
    await vi.waitFor(async () =>
      expect(await fakeBrowser.tabs.query({ url: 'https://example.com/late' })).toHaveLength(1),
    );
  });
});
