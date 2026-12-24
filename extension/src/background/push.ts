// Push channel client: a WebSocket that tells us *when* to sync, and carries our API requests while
// it is up (see `api/tunnel.ts`). If it is down, nothing breaks; the periodic alarm still syncs, over HTTP.
//
// Browsers stop an idle background after 30 s, and the connection with it, unless something counts
// as activity: see `PushOptions.keepAwake`.

import { decodeCbor, encodeCbor } from '@/api/cbor';
import { type Command, type RecordChange, type StateResponse, clientHeader } from '@/api/client';
import { GAPS_MS, Keepalive } from './keepalive';
import { packFrame, unpackFrame } from '@/crypto';
import type { Tunnel, TunnelReply, TunnelRequest } from '@/api/tunnel';

export interface PushHandlers {
  /**
   * Connected and authenticated. Events may have been missed while down, so
   * catch up. `afterDrop`: the previous connection was lost, rather than this
   * being the first one or a replacement asked for. `state`: what `GET /v1/state` would answer now.
   */
  onReady(info: { afterDrop: boolean; state?: StateResponse }): void;
  /** An empty list means "sync everything". */
  onChanged(collections: string[]): void;
  /** As `onChanged`, for one collection, with what was written. */
  onRecords(change: RecordChange): void;
  /** A command for this device arrived: the command itself, unless it has to be asked for. */
  onCommand(command?: Command): void;
  onRevoked(): void;
  /** The account moved to this cell; the token needs it in front. */
  onMoved(cell: string): void;
}

export interface PushOptions {
  pingMs?: number;
  /** How long the channel may stay quiet; learns from how that goes. */
  keepalive?: Keepalive;
  /** How long a new connection may take to become ready before it is abandoned. */
  connectTimeoutMs?: number;
  /** How long a small request may go unanswered before the connection is presumed dead. */
  answerMs?: number;
  /** Reconnect delays in ms, used in order; the last one repeats. */
  backoffMs?: number[];
  WebSocketImpl?: typeof WebSocket;
  /**
   * Called every `awakeMs` while connected, to do something the browser counts as activity.
   * Firefox stops a background page 30 s after its last extension event or API call, whatever its
   * WebSocket receives. For Chrome, traffic counts too, but the server's keepalives come less often.
   */
  keepAwake?: () => void;
  /** The `identity_tag` we know, so that the state in `ready` can leave the rest out. */
  known?: () => Promise<string | null>;
  awakeMs?: number;
}

// Mirrors `ubs_proto::close_code` (crates/ubs-proto); docs/protocol.md lists them.
const CLOSE_REVOKED = 4403;
/** The account moved to another cell, named in the close reason. */
const CLOSE_MOVED = 4421;

/** A message from the server (`PushMessage` in Rust); fields are read defensively. */
interface ServerMessage {
  type?: string;
  collections?: unknown;
  cell?: unknown;
}

/** A binary message from the server (`TunnelMessage` in Rust). */
type BinaryMessage =
  | { type: 'ready'; state: StateResponse | null }
  | ({ type: 'records' } & RecordChange)
  | ({ type: 'command' } & Command)
  | { type: 'reply'; id: number; status: number; body: Uint8Array };

interface Waiting {
  resolve(reply: TunnelReply): void;
  reject(err: Error): void;
  timer: ReturnType<typeof setTimeout>;
}

/** Fails a request as `fetch` would, so `isNetworkError` recognises it. */
const lost = () => new TypeError('Failed to fetch: the connection to the server was lost');

export class PushChannel implements Tunnel {
  private ws: WebSocket | undefined;
  private pingTimer: ReturnType<typeof setInterval> | undefined;
  private awakeTimer: ReturnType<typeof setInterval> | undefined;
  private retryTimer: ReturnType<typeof setTimeout> | undefined;
  private failures = 0;
  private stopped = true;
  /** The last connection was lost; reported with the next `ready`. */
  private dropped = false;
  /** When the server last sent anything; it answers every ping. */
  private lastHeard = 0;
  private connectTimer: ReturnType<typeof setTimeout> | undefined;
  private ready = false;
  private nextId = 1;
  private readonly waiting = new Map<number, Waiting>();
  private readonly answerMs: number;
  private readonly keepalive: Keepalive;
  private readonly fixedPingMs: number | undefined;
  private readonly checkMs: number;
  /** When the silence was last looked at; 0 while not connected. */
  private checkedAt = 0;
  private answerTimer: ReturnType<typeof setTimeout> | undefined;
  private readonly connectTimeoutMs: number;
  private readonly backoffMs: number[];
  private readonly WS: typeof WebSocket;
  private readonly keepAwake: (() => void) | undefined;
  private readonly awakeMs: number;
  private readonly known: () => Promise<string | null>;
  private watched: string[] | undefined;

  constructor(
    readonly url: string,
    readonly token: string,
    private readonly handlers: PushHandlers,
    options: PushOptions = {},
  ) {
    this.keepalive = options.keepalive ?? new Keepalive();
    this.fixedPingMs = options.pingMs;
    this.answerMs = options.answerMs ?? 8_000;
    this.checkMs = options.pingMs !== undefined ? options.pingMs : 20_000;
    this.connectTimeoutMs = options.connectTimeoutMs ?? 10_000;
    this.backoffMs = options.backoffMs ?? [1_000, 2_000, 5_000, 10_000, 30_000, 60_000];
    this.WS = options.WebSocketImpl ?? WebSocket;
    this.keepAwake = options.keepAwake;
    this.known = options.known ?? (async () => null);
    this.awakeMs = options.awakeMs ?? 20_000;
  }

  /** After this much silence we ping; the server's keepalives come sooner. */
  private get pingMs(): number {
    return this.fixedPingMs ?? this.keepalive.ms + 5_000;
  }

  /** A connection that hears nothing for this long is presumed dead. */
  private get silenceMs(): number {
    return this.fixedPingMs !== undefined ? this.fixedPingMs * 2.5 : this.keepalive.ms + 25_000;
  }

  /** The user is back: if the connection is gone, or doesn't answer after a while of silence, get another. */
  check(): void {
    const ws = this.ws;
    if (!this.connected) return this.reconnectNow(true);
    const silent = Date.now() - this.lastHeard;
    if (!ws || silent < GAPS_MS[0]) return;
    const heard = this.lastHeard;
    ws.send(JSON.stringify({ type: 'ping' }));
    clearTimeout(this.answerTimer);
    this.answerTimer = setTimeout(() => {
      if (this.ws === ws && this.lastHeard === heard) this.reconnectNow(true);
    }, this.answerMs);
  }

  /** Hear only about changes to these collections; until called, about all. */
  watch(collections: string[]): void {
    if (this.watched?.join() === collections.join()) return;
    this.watched = collections;
    // One still connecting sends the list along with its token.
    if (this.ws?.readyState === this.WS.OPEN) this.ws.send(JSON.stringify({ type: 'watch', collections }));
  }

  /** Open, and the server has answered recently. */
  get connected(): boolean {
    return this.ws?.readyState === this.WS.OPEN && Date.now() - this.lastHeard < this.silenceMs;
  }

  /** Heard from within about one keepalive. Not after the machine slept: then the first request goes over HTTP. */
  get usable(): boolean {
    return this.ready && this.connected && !this.slept && Date.now() - this.lastHeard < this.pingMs;
  }

  /** Our timers stood still, so the silence says nothing about the connection. */
  private get slept(): boolean {
    return Date.now() - this.checkedAt > 2 * this.checkMs;
  }

  request(request: TunnelRequest): Promise<TunnelReply> {
    const ws = this.ws;
    if (!ws || !this.ready) return Promise.reject(lost());
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      // Room for a slow uplink: 10 KB a second.
      const ms = this.answerMs + (request.body?.length ?? 0) / 10;
      const timer = setTimeout(() => this.reconnectNow(true), ms);
      this.waiting.set(id, { resolve, reject, timer });
      // cbor-x writes a number past 32 bits as a float, which the server doesn't take for a timestamp.
      const since = request.since === undefined ? undefined : BigInt(request.since);
      ws.send(
        packFrame(encodeCbor({ id, ...request, ...(since !== undefined && { since }) })) as Uint8Array<ArrayBuffer>,
      );
    });
  }

  /** The connection is gone: whatever still waits for an answer won't get one. */
  private abandon(): void {
    this.ready = false;
    this.stopPings();
    const waiting = [...this.waiting.values()];
    this.waiting.clear();
    for (const w of waiting) {
      clearTimeout(w.timer);
      w.reject(lost());
    }
  }

  start(): void {
    if (!this.stopped) return;
    this.stopped = false;
    this.connect();
  }

  stop(): void {
    this.stopped = true;
    clearTimeout(this.retryTimer);
    clearTimeout(this.connectTimer);
    this.abandon();
    const ws = this.ws;
    this.ws = undefined;
    ws?.close(1000);
  }

  /**
   * Replaces the connection with a fresh one. After the machine sleeps, a socket can look open
   * while its network path is gone, and waiting for a ping to fail would delay catch-up.
   * The new connection's `ready` makes the caller sync.
   */
  reconnectNow(afterDrop = false): void {
    if (this.stopped) return;
    this.dropped ||= afterDrop;
    clearTimeout(this.retryTimer);
    clearTimeout(this.connectTimer);
    this.abandon();
    const old = this.ws;
    this.ws = undefined; // so the old socket's close event is ignored
    old?.close(1000);
    this.failures = 0;
    this.connect();
  }

  private connect(): void {
    const ws = new this.WS(this.url);
    ws.binaryType = 'arraybuffer';
    this.ws = ws;
    // When Android freezes the browser, a connection can hang half-made until
    // the OS gives up minutes later; nothing else would notice, as pings only
    // start once ready.
    clearTimeout(this.connectTimer);
    this.connectTimer = setTimeout(() => {
      if (this.ws !== ws) return;
      this.ws = undefined; // so its close event is ignored
      ws.close(1000);
      this.scheduleReconnect();
    }, this.connectTimeoutMs);
    const client = clientHeader() ?? undefined;
    const auth = { type: 'auth', token: this.token, keepalive: 'server', requests: true, ...(client && { client }) };
    const known = this.known().catch(() => null);
    ws.onopen = async () => {
      const tag = (await known) ?? undefined;
      if (this.ws === ws)
        ws.send(
          packFrame(
            encodeCbor({
              ...auth,
              keepalive_ms: this.keepalive.ms,
              ...(tag && { known: tag }),
              ...(this.watched && { watch: this.watched }),
            }),
          ) as Uint8Array<ArrayBuffer>,
        );
    };
    ws.onmessage = (event) => {
      if (this.ws !== ws) return;
      const quiet = Date.now() - this.lastHeard;
      this.lastHeard = Date.now();
      if (typeof event.data !== 'string') return this.onBinary(ws, new Uint8Array(event.data as ArrayBuffer));
      const raw = event.data;
      // One-way 1-byte server keepalive frame.
      if (raw.length <= 1) {
        if (this.keepalive.survived(quiet)) ws.send(JSON.stringify({ type: 'keepalive', ms: this.keepalive.ms }));
        return;
      }
      let msg: ServerMessage;
      try {
        msg = JSON.parse(raw) as ServerMessage;
      } catch {
        return;
      }
      this.onMessage(ws, msg);
    };
    ws.onclose = (event) => {
      if (this.ws !== ws) return; // superseded or stopped
      this.onClose(event);
    };
    // Errors are followed by close, which handles reconnecting.
    ws.onerror = () => undefined;
  }

  private onReady(ws: WebSocket, state?: StateResponse): void {
    clearTimeout(this.connectTimer);
    this.failures = 0;
    this.startPings(ws);
    const afterDrop = this.dropped;
    this.dropped = false;
    this.handlers.onReady({ afterDrop, state });
  }

  private onBinary(ws: WebSocket, data: Uint8Array): void {
    let msg: BinaryMessage;
    try {
      msg = decodeCbor(unpackFrame(data) ?? data) as BinaryMessage;
    } catch {
      return;
    }
    switch (msg.type) {
      case 'ready':
        this.ready = true;
        this.onReady(ws, msg.state ?? undefined);
        break;
      case 'records':
        this.handlers.onRecords({ collection: msg.collection, since: msg.since, page: msg.page });
        break;
      case 'command':
        this.handlers.onCommand({
          id: msg.id,
          sender_device: msg.sender_device,
          created: msg.created,
          payload: msg.payload,
        });
        break;
      case 'reply': {
        const waiting = this.waiting.get(msg.id);
        this.waiting.delete(msg.id);
        clearTimeout(waiting?.timer);
        waiting?.resolve({ status: msg.status, body: msg.body });
        break;
      }
    }
  }

  private onMessage(ws: WebSocket, msg: ServerMessage): void {
    switch (msg.type) {
      case 'ready':
        this.onReady(ws);
        break;
      case 'changed':
        this.handlers.onChanged(Array.isArray(msg.collections) ? msg.collections.map(String) : []);
        break;
      case 'command':
        this.handlers.onCommand();
        break;
      case 'device_revoked':
        this.stopThen(() => this.handlers.onRevoked());
        break;
      case 'account_moved':
        // The close (4421) that follows says the same; act once.
        if (typeof msg.cell === 'string') this.stopThen(() => this.handlers.onMoved(msg.cell as string));
        break;
    }
  }

  /** The channel is finished for good (the device was revoked, or the account moved): stop it, then tell the handler. */
  private stopThen(notify: () => void): void {
    this.stop();
    notify();
  }

  private stopPings(): void {
    clearInterval(this.pingTimer);
    clearInterval(this.awakeTimer);
    clearTimeout(this.answerTimer);
    this.checkedAt = 0;
  }

  private startPings(ws: WebSocket): void {
    this.stopPings();
    if (this.keepAwake) this.awakeTimer = setInterval(this.keepAwake, this.awakeMs);
    this.checkedAt = Date.now();
    this.pingTimer = setInterval(() => {
      // A socket can look open long after its network path is gone (until TCP gives up); the server
      // sends a 1-byte keepalive after each `keepalive.ms` of quiet, and answers pings, so silence means dead.
      const silent = Date.now() - this.lastHeard;
      if (silent > this.silenceMs) {
        this.noteLoss();
        return this.reconnectNow(true);
      }
      this.checkedAt = Date.now();
      if (silent >= this.pingMs) ws.send(JSON.stringify({ type: 'ping' }));
    }, this.checkMs);
  }

  /** The connection went away by itself: perhaps for having been quiet, unless the machine slept. */
  private noteLoss(): void {
    if (this.checkedAt > 0 && !this.slept) this.keepalive.lost(Date.now() - this.lastHeard);
  }

  private onClose(event: CloseEvent): void {
    clearTimeout(this.connectTimer);
    // 1006: no goodbye, as when something in between gives up.
    if (event.code === 1006) this.noteLoss();
    this.abandon();
    this.ws = undefined;
    if (this.stopped) return;
    if (event.code === CLOSE_REVOKED) return this.stopThen(() => this.handlers.onRevoked());
    if (event.code === CLOSE_MOVED && event.reason) return this.stopThen(() => this.handlers.onMoved(event.reason));
    this.scheduleReconnect();
  }

  private scheduleReconnect(): void {
    this.dropped = true;
    const base = this.backoffMs[Math.min(this.failures, this.backoffMs.length - 1)] ?? 60_000;
    this.failures += 1;
    // Jitter spreads reconnects out after a server restart, most of all the first ones: each asks
    // the server for the account's state.
    const delay = base * (this.failures === 1 ? 0.5 + Math.random() * 4.5 : 0.75 + Math.random() * 0.5);
    this.retryTimer = setTimeout(() => {
      if (!this.stopped) this.connect();
    }, delay);
  }
}
