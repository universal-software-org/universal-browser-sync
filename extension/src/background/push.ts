// Push channel client: a WebSocket that tells us *when* to sync. If it is down,
// nothing breaks; the periodic alarm still syncs.
//
// Chrome (116+) keeps an MV3 service worker alive while its WebSocket has
// traffic at least every 30s, hence the 20s ping.

export interface PushHandlers {
  /**
   * Connected and authenticated. Events may have been missed while down, so
   * catch up. `afterDrop`: the previous connection was lost, rather than this
   * being the first one or a replacement asked for.
   */
  onReady(info: { afterDrop: boolean }): void;
  /** An empty list means "sync everything". */
  onChanged(collections: string[]): void;
  onCommand(): void;
  onRevoked(): void;
  /** The account moved to this cell; the token needs it in front. */
  onMoved(cell: string): void;
}

export interface PushOptions {
  pingMs?: number;
  /** How long a new connection may take to become ready before it is abandoned. */
  connectTimeoutMs?: number;
  /** Reconnect delays in ms, used in order; the last one repeats. */
  backoffMs?: number[];
  WebSocketImpl?: typeof WebSocket;
  /**
   * Called every `awakeMs` while connected, to do something the browser counts as activity.
   * Firefox stops a background page 30 s after its last extension event or API call, whatever its
   * WebSocket receives, and the connection with it.
   */
  keepAwake?: () => void;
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

export class PushChannel {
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
  private readonly pingMs: number;
  private readonly checkMs: number;
  private readonly connectTimeoutMs: number;
  private readonly backoffMs: number[];
  private readonly WS: typeof WebSocket;
  private readonly keepAwake: (() => void) | undefined;
  private readonly awakeMs: number;

  constructor(
    readonly url: string,
    readonly token: string,
    private readonly handlers: PushHandlers,
    options: PushOptions = {},
  ) {
    this.pingMs = options.pingMs ?? 25_000;
    this.checkMs = options.pingMs !== undefined ? options.pingMs : 26_000;
    this.connectTimeoutMs = options.connectTimeoutMs ?? 10_000;
    this.backoffMs = options.backoffMs ?? [1_000, 2_000, 5_000, 10_000, 30_000, 60_000];
    this.WS = options.WebSocketImpl ?? WebSocket;
    this.keepAwake = options.keepAwake;
    this.awakeMs = options.awakeMs ?? 20_000;
  }

  /** Open, and the server has answered recently. */
  get connected(): boolean {
    return this.ws?.readyState === this.WS.OPEN && Date.now() - this.lastHeard < this.silenceMs;
  }

  /** A connection that hears nothing for this long is presumed dead. */
  private get silenceMs(): number {
    return this.pingMs * 2.5;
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
    this.stopPings();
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
    this.stopPings();
    const old = this.ws;
    this.ws = undefined; // so the old socket's close event is ignored
    old?.close(1000);
    this.failures = 0;
    this.connect();
  }

  private connect(): void {
    const ws = new this.WS(this.url);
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
    ws.onopen = () => ws.send(JSON.stringify({ type: 'auth', token: this.token, keepalive: 'server' }));
    ws.onmessage = (event) => {
      if (this.ws !== ws) return;
      this.lastHeard = Date.now();
      const raw = String(event.data);
      // One-way 1-byte server keepalive frame.
      if (raw.length <= 1) return;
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

  private onMessage(ws: WebSocket, msg: ServerMessage): void {
    switch (msg.type) {
      case 'ready': {
        clearTimeout(this.connectTimer);
        this.failures = 0;
        this.startPings(ws);
        const afterDrop = this.dropped;
        this.dropped = false;
        this.handlers.onReady({ afterDrop });
        break;
      }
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
  }

  private startPings(ws: WebSocket): void {
    this.stopPings();
    if (this.keepAwake) this.awakeTimer = setInterval(this.keepAwake, this.awakeMs);
    this.pingTimer = setInterval(() => {
      // A socket can look open long after its network path is gone (until
      // TCP gives up); the server sends a 1-byte keepalive every 25s (and
      // answers every ping on older servers), so silence means dead.
      const silent = Date.now() - this.lastHeard;
      if (silent > this.silenceMs) this.reconnectNow(true);
      else if (silent >= this.pingMs) ws.send(JSON.stringify({ type: 'ping' }));
    }, this.checkMs);
  }

  private onClose(event: CloseEvent): void {
    clearTimeout(this.connectTimer);
    this.stopPings();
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
    // Jitter spreads reconnects out after a server restart.
    const delay = base * (0.75 + Math.random() * 0.5);
    this.retryTimer = setTimeout(() => {
      if (!this.stopped) this.connect();
    }, delay);
  }
}
