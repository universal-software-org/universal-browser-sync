// Push channel client: a WebSocket that tells us *when* to sync. If it is down,
// nothing breaks; the periodic alarm still syncs.
//
// Chrome (116+) keeps an MV3 service worker alive while its WebSocket has
// traffic at least every 30s, hence the 20s ping.

export interface PushHandlers {
  /** Connected and authenticated. Events may have been missed while down, so catch up. */
  onReady(): void;
  /** An empty list means "sync everything". */
  onChanged(collections: string[]): void;
  onCommand(): void;
  onRevoked(): void;
}

export interface PushOptions {
  pingMs?: number;
  /** Reconnect delays in ms, used in order; the last one repeats. */
  backoffMs?: number[];
  WebSocketImpl?: typeof WebSocket;
}

const CLOSE_REVOKED = 4403;

export class PushChannel {
  private ws: WebSocket | undefined;
  private pingTimer: ReturnType<typeof setInterval> | undefined;
  private retryTimer: ReturnType<typeof setTimeout> | undefined;
  private failures = 0;
  private stopped = true;
  private readonly pingMs: number;
  private readonly backoffMs: number[];
  private readonly WS: typeof WebSocket;

  constructor(
    readonly url: string,
    readonly token: string,
    private readonly handlers: PushHandlers,
    options: PushOptions = {},
  ) {
    this.pingMs = options.pingMs ?? 20_000;
    this.backoffMs = options.backoffMs ?? [1_000, 2_000, 5_000, 10_000, 30_000, 60_000];
    this.WS = options.WebSocketImpl ?? WebSocket;
  }

  get connected(): boolean {
    return this.ws?.readyState === this.WS.OPEN;
  }

  start(): void {
    if (!this.stopped) return;
    this.stopped = false;
    this.connect();
  }

  stop(): void {
    this.stopped = true;
    clearTimeout(this.retryTimer);
    clearInterval(this.pingTimer);
    const ws = this.ws;
    this.ws = undefined;
    ws?.close(1000);
  }

  /**
   * Replaces the connection with a fresh one. After the machine sleeps, a socket can look open
   * while its network path is gone, and waiting for a ping to fail would delay catch-up.
   * The new connection's `ready` makes the caller sync.
   */
  reconnectNow(): void {
    if (this.stopped) return;
    clearTimeout(this.retryTimer);
    clearInterval(this.pingTimer);
    const old = this.ws;
    this.ws = undefined; // so the old socket's close event is ignored
    old?.close(1000);
    this.failures = 0;
    this.connect();
  }

  private connect(): void {
    const ws = new this.WS(this.url);
    this.ws = ws;
    ws.onopen = () => ws.send(JSON.stringify({ type: 'auth', token: this.token }));
    ws.onmessage = (event) => {
      if (this.ws !== ws) return;
      let msg: { type?: string; collections?: unknown };
      try {
        msg = JSON.parse(String(event.data)) as typeof msg;
      } catch {
        return;
      }
      switch (msg.type) {
        case 'ready':
          this.failures = 0;
          clearInterval(this.pingTimer);
          this.pingTimer = setInterval(() => ws.send(JSON.stringify({ type: 'ping' })), this.pingMs);
          this.handlers.onReady();
          break;
        case 'changed':
          this.handlers.onChanged(Array.isArray(msg.collections) ? msg.collections.map(String) : []);
          break;
        case 'command':
          this.handlers.onCommand();
          break;
        case 'device_revoked':
          this.stop();
          this.handlers.onRevoked();
          break;
      }
    };
    ws.onclose = (event) => {
      if (this.ws !== ws) return; // superseded or stopped
      clearInterval(this.pingTimer);
      this.ws = undefined;
      if (this.stopped) return;
      if (event.code === CLOSE_REVOKED) {
        this.stop();
        this.handlers.onRevoked();
        return;
      }
      this.scheduleReconnect();
    };
    // Errors are followed by close, which handles reconnecting.
    ws.onerror = () => undefined;
  }

  private scheduleReconnect(): void {
    const base = this.backoffMs[Math.min(this.failures, this.backoffMs.length - 1)] ?? 60_000;
    this.failures += 1;
    // Jitter spreads reconnects out after a server restart.
    const delay = base * (0.75 + Math.random() * 0.5);
    this.retryTimer = setTimeout(() => {
      if (!this.stopped) this.connect();
    }, delay);
  }
}
