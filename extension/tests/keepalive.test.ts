import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { GAPS_MS, Keepalive, type KeepaliveState } from '@/background/keepalive';
import { PushChannel, type PushHandlers } from '@/background/push';

import { pushed } from './helpers';

const [SHORT, MIDDLE, LONG] = GAPS_MS;
const DAY = 24 * 3600_000;

describe('Keepalive', () => {
  beforeEach(() => void vi.useFakeTimers());
  afterEach(() => void vi.useRealTimers());

  const prove = (k: Keepalive) => {
    for (let i = 0; i < 3; i++) k.survived(k.ms);
  };

  it('waits longer once three quiet gaps went well, and no longer than the longest', () => {
    const saved: KeepaliveState[] = [];
    const k = new Keepalive({ step: 0 }, (s) => saved.push(s));
    expect([k.survived(SHORT), k.survived(SHORT), k.survived(SHORT)]).toEqual([false, false, true]);
    expect(k.ms).toBe(MIDDLE);
    prove(k);
    expect(k.ms).toBe(LONG);
    prove(k);
    expect(k.ms).toBe(LONG);
    expect(saved).toEqual([{ step: 1 }, { step: 2 }]);
  });

  it('learns nothing from a keepalive that came early', () => {
    const k = new Keepalive({ step: 1 });
    for (let i = 0; i < 9; i++) expect(k.survived(SHORT)).toBe(false);
  });

  it('goes back when the longer gap lost the connection, and tries it again a day later', () => {
    const k = new Keepalive({ step: 1 });
    k.lost(60_000); // such as nginx's default
    expect(k.ms).toBe(SHORT);
    prove(k);
    prove(k);
    expect(k.ms).toBe(SHORT);
    vi.advanceTimersByTime(DAY + 1);
    prove(k);
    expect(k.ms).toBe(MIDDLE);
  });

  it('a gap below one that failed stays allowed', () => {
    const k = new Keepalive({ step: 2 });
    k.lost(100_000);
    expect(k.ms).toBe(MIDDLE);
    k.lost(30_000);
    expect(k.ms).toBe(MIDDLE);
    prove(k);
    prove(k);
    expect(k.ms).toBe(MIDDLE);
  });

  it('a loss the shorter gap would not have prevented changes nothing', () => {
    const k = new Keepalive({ step: 1 });
    k.lost(SHORT);
    expect(k.ms).toBe(MIDDLE);
  });
});

/** The server and the network between: drops a connection that is quiet for `allowsMs`, or eats everything if `silently`. */
function network(allowsMs: number, silently = false) {
  const sockets: Socket[] = [];
  class Socket {
    static OPEN = 1;
    readyState = 0;
    onopen: (() => void) | null = null;
    onmessage: ((e: { data: string }) => void) | null = null;
    onclose: ((e: { code: number }) => void) | null = null;
    onerror = null;
    keepalives = 0;
    pings = 0;
    dead = false;
    private gap = 0;
    private next: ReturnType<typeof setTimeout> | undefined;
    private drop: ReturnType<typeof setTimeout> | undefined;
    constructor() {
      sockets.push(this);
      setTimeout(() => {
        this.readyState = 1;
        this.onopen?.();
      }, 1);
    }
    private used() {
      clearTimeout(this.drop);
      this.drop = setTimeout(() => {
        this.dead = true;
        if (!silently) this.onclose?.({ code: 1006 });
      }, allowsMs);
    }
    answer(data: string) {
      if (this.dead) return;
      this.used();
      this.onmessage?.({ data });
    }
    private keepalive() {
      clearTimeout(this.next);
      this.next = setTimeout(() => {
        if (!this.dead) this.keepalives += 1;
        this.answer(' ');
        this.keepalive();
      }, this.gap);
    }
    send(data: string | Uint8Array): void {
      const msg = pushed(data) as { type: string; keepalive_ms?: number; ms?: number };
      if (this.dead) return;
      this.used();
      if (msg.type === 'ping') {
        this.pings += 1;
        this.answer('{"type":"pong"}');
      }
      if (msg.type === 'auth' || msg.type === 'keepalive') {
        this.gap = (msg.keepalive_ms ?? msg.ms)!;
        this.keepalive();
      }
      if (msg.type === 'auth') this.answer('{"type":"ready"}');
    }
    close(): void {
      this.readyState = 3;
      clearTimeout(this.next);
      clearTimeout(this.drop);
      this.dead = true;
    }
  }
  return { sockets, WS: Socket as unknown as typeof WebSocket };
}

describe('PushChannel keepalives', () => {
  let push: PushChannel | undefined;
  beforeEach(() => void vi.useFakeTimers());
  afterEach(() => {
    push?.stop();
    vi.useRealTimers();
  });

  const handlers = new Proxy({}, { get: () => () => undefined }) as PushHandlers;
  const start = (WebSocketImpl: typeof WebSocket, keepalive = new Keepalive()) => {
    push = new PushChannel('ws://unused', 'token', handlers, { WebSocketImpl, keepalive });
    push.start();
    return push;
  };

  it('settle at 20 an hour where the network allows it, on one connection', async () => {
    const { sockets, WS } = network(3600_000);
    start(WS);
    await vi.advanceTimersByTimeAsync(3600_000);
    const before = sockets[0]!.keepalives;
    await vi.advanceTimersByTimeAsync(3600_000);
    expect(sockets).toHaveLength(1);
    expect(sockets[0]!.keepalives - before).toBe(20);
    expect(sockets[0]!.pings).toBe(0);
    expect(push!.connected).toBe(true);
  });

  it.each([
    ['closes', false],
    ['silently drops', true],
  ])('a proxy that %s what is quiet for a minute costs one connection a day', async (_, silently) => {
    const { sockets, WS } = network(60_000, silently);
    start(WS);
    await vi.advanceTimersByTimeAsync(DAY);
    expect(sockets).toHaveLength(2);
    expect(push!.connected).toBe(true);
  });

  it('a machine that slept did not lose the connection to its network', async () => {
    const { sockets, WS } = network(3600_000);
    const keepalive = new Keepalive({ step: 2 });
    start(WS, keepalive);
    await vi.advanceTimersByTimeAsync(1_000);
    (push as unknown as { ready: boolean }).ready = true; // as a binary `ready` does
    expect(push!.usable).toBe(true);
    // Timers stand still while the clock moves on, and the server gives up on us.
    sockets[0]!.dead = true;
    vi.setSystemTime(Date.now() + 60_000);
    expect(push!.usable).toBe(false);
    vi.setSystemTime(Date.now() + 3600_000);
    await vi.advanceTimersByTimeAsync(60_000);
    expect(sockets).toHaveLength(2);
    expect(keepalive.ms).toBe(LONG);
  });

  it('a quiet channel is tried when the user returns, and replaced if nothing answers', async () => {
    const { sockets, WS } = network(3600_000);
    const channel = start(WS, new Keepalive({ step: 2 }));
    await vi.advanceTimersByTimeAsync(100_000);
    channel.check();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(sockets[0]!.pings).toBe(1);
    expect(sockets).toHaveLength(1);
    channel.check(); // heard from just now, so left alone
    expect(sockets[0]!.pings).toBe(1);

    await vi.advanceTimersByTimeAsync(160_000);
    sockets[0]!.dead = true;
    channel.check();
    await vi.advanceTimersByTimeAsync(10_000);
    expect(sockets).toHaveLength(2);
    expect(channel.connected).toBe(true);
  });

  it('a connection that is not up is replaced when the user returns', async () => {
    const { sockets, WS } = network(3600_000);
    const channel = start(WS);
    channel.check();
    await vi.advanceTimersByTimeAsync(10);
    expect(sockets).toHaveLength(2);
    expect(channel.connected).toBe(true);
  });
});
