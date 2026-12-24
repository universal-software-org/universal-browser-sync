import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { SyncClient, isNetworkError } from '@/api/client';
import { tunnelledFetch } from '@/api/tunnel';
import { PushChannel, type PushHandlers } from '@/background/push';
import { sendTab } from '@/sync/commands';

import { type TestDevice, READY, addDevice, signupDevice } from './helpers';

/** Records handler calls and lets tests await the next one. */
function recorder() {
  const events: string[] = [];
  let waiters: Array<() => void> = [];
  const push = (e: string) => {
    events.push(e);
    waiters.forEach((w) => w());
    waiters = [];
  };
  const handlers: PushHandlers = {
    onReady: ({ afterDrop }) => push(afterDrop ? 'ready:after-drop' : 'ready'),
    onChanged: (c) => push(`changed:${c.join(',')}`),
    onRecords: () => undefined,
    onCommand: () => push('command'),
    onFailed: () => push('failed'),
    onRevoked: () => push('revoked'),
    onMoved: (cell) => push(`moved:${cell}`),
  };
  const until = async (pred: (events: string[]) => boolean, ms = 5000) => {
    const deadline = Date.now() + ms;
    while (!pred(events)) {
      if (Date.now() > deadline) throw new Error(`timed out; events so far: ${events.join(' ')}`);
      await new Promise<void>((resolve) => {
        waiters.push(resolve);
        setTimeout(resolve, 100);
      });
    }
  };
  return { events, handlers, until };
}

function channel(device: TestDevice, handlers: PushHandlers, options = {}) {
  return new PushChannel(device.client.pushUrl(), device.client.token!, handlers, options);
}

describe('PushChannel against the real server', () => {
  it('replaces its connection on demand and reports ready again', async () => {
    const a = await signupDevice();
    const r = recorder();
    const push = channel(a, r.handlers);
    push.start();
    try {
      await r.until((e) => e.filter((x) => x === 'ready').length === 1);
      push.reconnectNow();
      await r.until((e) => e.filter((x) => x === 'ready').length === 2);
      expect(push.connected).toBe(true);
    } finally {
      push.stop();
    }
  });

  it('keeps the background awake while connected, and lets it sleep after', async () => {
    const a = await signupDevice();
    const r = recorder();
    let calls = 0;
    const push = channel(a, r.handlers, { keepAwake: () => void calls++, awakeMs: 20 });
    push.start();
    await r.until((e) => e.includes('ready'));
    await vi.waitFor(() => expect(calls).toBeGreaterThan(2));
    push.stop();
    const after = calls;
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(calls).toBe(after);
  });

  it('reports changes from other devices and commands addressed to it', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const rb = recorder();
    const push = channel(b, rb.handlers);
    push.start();
    try {
      await rb.until((e) => e.includes('ready'));
      await a.client.uploadRecords('tabs', [
        { id: 'x', schema: 1, deleted: false, payload: new Uint8Array([1]), ttl_secs: null },
      ]);
      await rb.until((e) => e.includes('changed:tabs'));

      await sendTab(a.client, a.key, { deviceId: a.deviceId, deviceName: 'A' }, b.deviceId, {
        url: 'https://example.com/',
        title: 'x',
      });
      await rb.until((e) => e.includes('command'));
    } finally {
      push.stop();
    }
  });

  it('stops for good when the device is revoked', async () => {
    const a = await signupDevice();
    const b = await addDevice(a);
    const rb = recorder();
    const WS = vi.fn(function (this: unknown, url: string) {
      return new WebSocket(url);
    }) as unknown as typeof WebSocket;
    Object.assign(WS, { OPEN: WebSocket.OPEN });
    const push = channel(b, rb.handlers, { WebSocketImpl: WS, backoffMs: [10] });
    push.start();
    await rb.until((e) => e.includes('ready'));
    await a.client.revokeDevice(b.deviceId);
    await rb.until((e) => e.includes('revoked'));
    await new Promise((r) => setTimeout(r, 200));
    expect(WS).toHaveBeenCalledTimes(1); // no reconnect attempts
    expect(push.connected).toBe(false);
  });

  it('reconnects with backoff after the connection drops', async () => {
    const a = await signupDevice();
    const ra = recorder();
    const sockets: WebSocket[] = [];
    const WS = function (url: string) {
      const ws = new WebSocket(url);
      sockets.push(ws);
      return ws;
    } as unknown as typeof WebSocket;
    Object.assign(WS, { OPEN: WebSocket.OPEN });
    const push = channel(a, ra.handlers, { WebSocketImpl: WS, backoffMs: [20] });
    push.start();
    try {
      await ra.until((e) => e.filter((x) => x === 'ready').length === 1);
      sockets[0]!.close(); // simulate a network drop
      await ra.until((e) => e.includes('ready:after-drop'));
      expect(sockets).toHaveLength(2);
      // The caller spreads its catch-up after a drop, but not on the first connection.
      expect(ra.events).toEqual(['ready', 'failed', 'ready:after-drop']);
    } finally {
      push.stop();
    }
  });
});

describe('requests over the push channel', () => {
  /** A device's API client whose requests go over `push`, and a count of those that went over HTTP. */
  function tunnelled(a: TestDevice, push: PushChannel) {
    const http = vi.fn<typeof fetch>((input, init) => fetch(input, init));
    const transport = tunnelledFetch(a.client.baseUrl, () => push, http);
    return { http, client: new SyncClient(a.client.baseUrl, a.client.token, undefined, undefined, transport) };
  }
  const record = (id: string, size: number) => ({
    id,
    schema: 1,
    deleted: false,
    payload: new Uint8Array(size).fill(7),
    ttl_secs: null,
  });

  it('answer as HTTP does, errors included', async () => {
    const a = await signupDevice();
    const r = recorder();
    const push = channel(a, r.handlers);
    const { http, client } = tunnelled(a, push);
    push.start();
    try {
      await r.until((e) => e.includes('ready'));
      const { modified } = await client.uploadRecords('tabs', [record('x', 10)], 0);
      const page = await client.getRecords('tabs', { since: 0 });
      expect(page).toEqual(await a.client.getRecords('tabs', { since: 0 }));
      expect(page.last_modified).toBe(modified);
      await expect(client.uploadRecords('tabs', [record('x', 10)], 0)).rejects.toMatchObject({ status: 412 });
      // A real precondition: a timestamp too large for 32 bits.
      expect((await client.uploadRecords('tabs', [record('x', 11)], modified)).modified).toBeGreaterThan(modified);
      expect(await client.usage()).toEqual(await a.client.usage()); // JSON
      await expect(client.revokeDevice(crypto.randomUUID())).rejects.toMatchObject({ code: 'not_found' });
      expect(http).not.toHaveBeenCalled();
    } finally {
      push.stop();
    }
  });

  it('go over HTTP when too large for the channel, either way', async () => {
    const a = await signupDevice();
    const r = recorder();
    const push = channel(a, r.handlers);
    const { http, client } = tunnelled(a, push);
    push.start();
    try {
      await r.until((e) => e.includes('ready'));
      await client.uploadRecords('tabs', [record('x', 200_000)]);
      expect(http).toHaveBeenCalledTimes(1);
      await client.uploadRecords('tabs', [record('y', 100_000)]);
      expect(http).toHaveBeenCalledTimes(1);
      expect((await client.getRecords('tabs', { since: 0 })).records).toHaveLength(2);
      expect(http).toHaveBeenCalledTimes(2);
      expect(push.connected).toBe(true);
    } finally {
      push.stop();
    }
  });

  it('that get no answer give up on the connection: a read is asked again over HTTP, a write fails', async () => {
    const a = await signupDevice();
    const r = recorder();
    const push = channel(a, r.handlers, { answerMs: 50, backoffMs: [10] });
    const { http, client } = tunnelled(a, push);
    push.start();
    try {
      await r.until((e) => e.includes('ready'));
      const goSilent = () => {
        const ws = (push as unknown as { ws: WebSocket }).ws;
        ws.send = () => undefined; // sent, but the network path is gone
      };
      goSilent();
      expect(await client.devices()).toHaveLength(1);
      expect(http).toHaveBeenCalledTimes(1);
      await r.until((e) => e.includes('ready:after-drop'));
      goSilent();
      const err: unknown = await client.uploadRecords('tabs', [record('x', 10)]).catch((e: unknown) => e);
      expect(isNetworkError(err)).toBe(true);
      expect(http).toHaveBeenCalledTimes(1);
      expect((await a.client.getRecords('tabs', { since: 0 })).records).toHaveLength(0);
    } finally {
      push.stop();
    }
  });
});

/** Sockets that open after 1 ms and answer the login, then send keepalives and answer pings only while `alive`. */
function fakeSockets({ hangFirst = 0, keepalives = true } = {}) {
  const sockets: FakeSocket[] = [];
  class FakeSocket {
    static OPEN = 1;
    readyState = 0;
    onopen: (() => void) | null = null;
    onmessage: ((e: { data: string | Uint8Array }) => void) | null = null;
    onclose: ((e: { code: number }) => void) | null = null;
    onerror: (() => void) | null = null;
    alive = true;
    sent: Array<Record<string, unknown>> = [];
    private quiet: ReturnType<typeof setTimeout> | undefined;

    constructor() {
      sockets.push(this);
      // A connection the network never completes: no open, no error, no close.
      if (sockets.length <= hangFirst) return;
      setTimeout(() => {
        this.readyState = 1;
        this.onopen?.();
      }, 1);
    }

    private answer(data: string | Uint8Array): void {
      if (!this.alive) return;
      this.onmessage?.({ data });
      clearTimeout(this.quiet);
      // As the server does after 45 s of quiet.
      if (keepalives) this.quiet = setTimeout(() => this.answer(' '), 45_000);
    }

    send(data: string): void {
      const message = JSON.parse(data) as Record<string, unknown>;
      this.sent.push(message);
      if (message.type === 'auth') setTimeout(() => this.answer(READY), 1);
      if (message.type === 'ping') setTimeout(() => this.answer('{"type":"pong"}'), 1);
    }

    close(): void {
      this.readyState = 3;
      clearTimeout(this.quiet);
    }
  }
  return { sockets, WS: FakeSocket as unknown as typeof WebSocket };
}

describe('PushChannel liveness', () => {
  let push: PushChannel | undefined;
  beforeEach(() => void vi.useFakeTimers());
  afterEach(() => {
    push?.stop();
    vi.useRealTimers();
  });
  const start = async (WebSocketImpl: typeof WebSocket) => {
    const r = recorder();
    push = new PushChannel('ws://unused', 'token', r.handlers, { WebSocketImpl });
    push.start();
    await vi.advanceTimersByTimeAsync(10);
    return { push, events: r.events };
  };

  it('gives up on a connection that never opens and tries again', async () => {
    const { sockets, WS } = fakeSockets({ hangFirst: 1 });
    const { events } = await start(WS);
    await vi.advanceTimersByTimeAsync(16_000);
    expect(events).toEqual(['failed', 'ready:after-drop']);
    expect(sockets.map((s) => s.readyState)).toEqual([3, 1]);
  });

  it('stays on one connection, on the keepalives of the server alone', async () => {
    const { sockets, WS } = fakeSockets();
    const { push, events } = await start(WS);
    for (let s = 0; s < 3600; s++) {
      await vi.advanceTimersByTimeAsync(1_000);
      expect(push.usable).toBe(true);
    }
    expect(sockets).toHaveLength(1);
    expect(sockets[0]!.sent).toEqual([expect.objectContaining({ type: 'auth', token: 'token', keepalive: 'server' })]);
    expect(events).toEqual(['ready']);
  });

  it('pings a server that sends no keepalives', async () => {
    const { sockets, WS } = fakeSockets({ keepalives: false });
    const { push } = await start(WS);
    await vi.advanceTimersByTimeAsync(3600_000);
    expect(sockets).toHaveLength(1);
    expect(push.connected).toBe(true);
  });

  it('replaces a connection the network dropped silently within 85 s, whenever that happened', async () => {
    for (let quiet = 0; quiet < 60_000; quiet += 5_000) {
      const { sockets, WS } = fakeSockets();
      const { push, events } = await start(WS);
      await vi.advanceTimersByTimeAsync(quiet);
      sockets[0]!.alive = false;
      await vi.advanceTimersByTimeAsync(85_010);
      expect(events).toEqual(['ready', 'ready:after-drop']);
      push.stop();
    }
  });

  it('does not trust a connection after the machine slept, until the server is heard', async () => {
    const { sockets, WS } = fakeSockets();
    const { push } = await start(WS);
    sockets[0]!.alive = false;
    // Timers stand still while the clock moves on.
    vi.setSystemTime(Date.now() + 55_000);
    expect(push.usable).toBe(false);
    await vi.advanceTimersByTimeAsync(14_000);
    expect(push.usable).toBe(false);
    await vi.advanceTimersByTimeAsync(20_000);
    expect(sockets).toHaveLength(2);
    expect(push.usable).toBe(true);
  });
});
