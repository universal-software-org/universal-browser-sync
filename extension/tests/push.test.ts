import { describe, expect, it, vi } from 'vitest';

import { PushChannel, type PushHandlers } from '@/background/push';
import { sendTab } from '@/sync/commands';

import { type TestDevice, addDevice, signupDevice } from './helpers';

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
    onReady: () => push('ready'),
    onChanged: (c) => push(`changed:${c.join(',')}`),
    onCommand: () => push('command'),
    onRevoked: () => push('revoked'),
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
      await ra.until((e) => e.filter((x) => x === 'ready').length === 2);
      expect(sockets).toHaveLength(2);
    } finally {
      push.stop();
    }
  });
});
