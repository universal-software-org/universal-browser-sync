// A raw TCP proxy that counts what crosses the wire: HTTP headers and WebSocket frames as
// well as bodies. It parses just enough HTTP/1.1 and WebSocket to say what the bytes were,
// and keeps no bodies or headers. TCP/IP overhead is not counted.
import { type AddressInfo, createConnection, createServer, type Socket } from 'node:net';

export interface Request {
  phase: string;
  time: number;
  connection: number;
  method: string;
  /** Without the query. */
  path: string;
  status?: number;
  /** Wire bytes of the request and of its response. */
  up: number;
  down: number;
}

export interface Frame {
  phase: string;
  time: number;
  connection: number;
  direction: 'up' | 'down';
  opcode: number;
  bytes: number;
  keepalive: boolean;
}

export interface ConnectionRecord {
  id: number;
  phase: string;
  opened: number;
  closed?: number;
  /** When it became a WebSocket. */
  upgraded?: number;
  up: number;
  down: number;
}

export interface Summary {
  seconds: number;
  requests: number;
  /** TCP connections opened in the phase. */
  connections: number;
  wsOpened: number;
  /** Fraction of the phase during which a WebSocket was open. */
  wsUpFraction: number;
  bytesUp: number;
  bytesDown: number;
  keepaliveFrames: number;
  byRequest: Record<string, { count: number; up: number; down: number }>;
}

/** `length` is a byte count; 'close' runs until the connection ends. */
type Body = number | 'chunked' | 'close' | 'upgrade';

interface Handlers {
  /** A message's start line and headers arrived; says how its body ends. */
  head(start: string, headers: Map<string, string>): Body;
  /** Bytes of the current message. */
  bytes(count: number): void;
  frame(opcode: number, payload: number, wire: number): void;
}

/** One direction of a connection. */
class Stream {
  private buffer = Buffer.alloc(0);
  private state: 'head' | 'length' | 'size' | 'chunk' | 'trailer' | 'close' | 'ws' = 'head';
  private left = 0;

  constructor(private readonly handlers: Handlers) {}

  feed(data: Buffer): void {
    this.buffer = Buffer.concat([this.buffer, data]);
    while (this.buffer.length > 0 && this.step());
  }

  /** The rest of this direction is WebSocket frames. */
  upgrade(): void {
    this.state = 'ws';
    while (this.buffer.length > 0 && this.step());
  }

  private take(count: number): Buffer {
    const taken = this.buffer.subarray(0, count);
    this.buffer = this.buffer.subarray(count);
    return taken;
  }

  private line(): string | undefined {
    const end = this.buffer.indexOf('\r\n');
    if (end < 0) return undefined;
    this.handlers.bytes(end + 2);
    return this.take(end + 2).toString('latin1', 0, end);
  }

  /** Consumes what it can; false when it needs more data. */
  private step(): boolean {
    switch (this.state) {
      case 'head': {
        const end = this.buffer.indexOf('\r\n\r\n');
        if (end < 0) return false;
        const [start = '', ...lines] = this.take(end + 4)
          .toString('latin1', 0, end)
          .split('\r\n');
        const headers = new Map(
          lines.map((l) => {
            const colon = l.indexOf(':');
            return [l.slice(0, colon).toLowerCase(), l.slice(colon + 1).trim()];
          }),
        );
        const body = this.handlers.head(start, headers);
        this.handlers.bytes(end + 4);
        if (body === 'chunked') this.state = 'size';
        else if (body === 'close') this.state = 'close';
        else if (body === 'upgrade') this.state = 'ws';
        else if (body > 0) {
          this.state = 'length';
          this.left = body;
        }
        return true;
      }
      case 'length':
      case 'chunk': {
        const n = Math.min(this.left, this.buffer.length);
        this.take(n);
        this.handlers.bytes(n);
        this.left -= n;
        if (this.left === 0) this.state = this.state === 'chunk' ? 'size' : 'head';
        return true;
      }
      case 'size': {
        const line = this.line();
        if (line === undefined) return false;
        const size = Number.parseInt(line, 16);
        if (size > 0) {
          this.state = 'chunk';
          this.left = size + 2;
        } else this.state = 'trailer';
        return true;
      }
      case 'trailer': {
        const line = this.line();
        if (line === undefined) return false;
        if (line === '') this.state = 'head';
        return true;
      }
      case 'close':
        this.handlers.bytes(this.take(this.buffer.length).length);
        return false;
      case 'ws': {
        const b = this.buffer;
        if (b.length < 2) return false;
        let payload = b[1]! & 0x7f;
        let header = 2;
        if (payload === 126) {
          if (b.length < 4) return false;
          payload = b.readUInt16BE(2);
          header = 4;
        } else if (payload === 127) {
          if (b.length < 10) return false;
          payload = Number(b.readBigUInt64BE(2));
          header = 10;
        }
        if (b[1]! & 0x80) header += 4; // mask
        const wire = header + payload;
        if (b.length < wire) return false;
        const opcode = b[0]! & 0x0f;
        this.take(wire);
        this.handlers.frame(opcode, payload, wire);
        return true;
      }
    }
  }
}

/** What the proxy saw, tagged with the phase that was current. */
export class Recorder {
  readonly requests: Request[] = [];
  readonly frames: Frame[] = [];
  readonly connections: ConnectionRecord[] = [];
  private readonly phases: Array<{ name: string; start: number }> = [];
  private readonly traffic: Record<string, { up: number; down: number }> = {};
  private current = '';

  constructor(private readonly now: () => number = Date.now) {
    this.phase('setup');
  }

  phase(name: string): void {
    this.current = name;
    this.phases.push({ name, start: this.now() });
  }

  /** A new connection: feed it what each side sends. */
  connect(): { up: (data: Buffer) => void; down: (data: Buffer) => void; close: () => void } {
    const record: ConnectionRecord = {
      id: this.connections.length + 1,
      phase: this.current,
      opened: this.now(),
      up: 0,
      down: 0,
    };
    this.connections.push(record);
    const waiting: Request[] = [];
    let sending: Request | undefined;
    let receiving: Request | undefined;

    const frame = (direction: 'up' | 'down') => (opcode: number, payload: number, wire: number) => {
      this.frames.push({
        phase: this.current,
        time: this.now(),
        connection: record.id,
        direction,
        opcode,
        bytes: wire,
        keepalive: direction === 'down' && opcode === 1 && payload === 1 && wire <= 3,
      });
    };
    const request = new Stream({
      head: (start, headers) => {
        const [method = '', target = ''] = start.split(' ');
        sending = {
          phase: this.current,
          time: this.now(),
          connection: record.id,
          method,
          path: target.split('?')[0]!,
          up: 0,
          down: 0,
        };
        this.requests.push(sending);
        waiting.push(sending);
        if (headers.get('transfer-encoding')?.includes('chunked')) return 'chunked';
        return Number(headers.get('content-length') ?? 0);
      },
      bytes: (n) => {
        if (sending) sending.up += n;
      },
      frame: frame('up'),
    });
    const response = new Stream({
      head: (start, headers) => {
        const status = Number(start.split(' ')[1]);
        // An interim response: the real one follows.
        receiving = waiting[0];
        if (status >= 100 && status < 200 && status !== 101) return 0;
        waiting.shift();
        if (receiving) receiving.status = status;
        if (status === 101) {
          record.upgraded = this.now();
          request.upgrade();
          return 'upgrade';
        }
        if (receiving?.method === 'HEAD' || status === 204 || status === 304) return 0;
        if (headers.get('transfer-encoding')?.includes('chunked')) return 'chunked';
        const length = headers.get('content-length');
        return length === undefined ? 'close' : Number(length);
      },
      bytes: (n) => {
        if (receiving) receiving.down += n;
      },
      frame: frame('down'),
    });

    const count = (direction: 'up' | 'down', n: number) => {
      record[direction] += n;
      this.traffic[this.current] ??= { up: 0, down: 0 };
      this.traffic[this.current]![direction] += n;
    };
    return {
      up: (data) => {
        count('up', data.length);
        request.feed(data);
      },
      down: (data) => {
        count('down', data.length);
        response.feed(data);
      },
      close: () => {
        record.closed ??= this.now();
      },
    };
  }

  summary(phase: string): Summary {
    const index = this.phases.findIndex((p) => p.name === phase);
    if (index < 0) throw new Error(`no phase ${phase}`);
    const start = this.phases[index]!.start;
    const end = this.phases[index + 1]?.start ?? this.now();

    // The union of the times WebSockets were open, clipped to the phase.
    let up = 0;
    let covered = start;
    for (const c of this.connections
      .filter((c) => c.upgraded !== undefined)
      .sort((a, b) => a.upgraded! - b.upgraded!)) {
      const from = Math.max(c.upgraded!, covered);
      const to = Math.min(c.closed ?? end, end);
      if (to <= from) continue;
      up += to - from;
      covered = to;
    }

    const requests = this.requests.filter((r) => r.phase === phase);
    const byRequest: Summary['byRequest'] = {};
    for (const r of requests) {
      const entry = (byRequest[`${r.method} ${r.path}`] ??= { count: 0, up: 0, down: 0 });
      entry.count += 1;
      entry.up += r.up;
      entry.down += r.down;
    }
    return {
      seconds: Math.round((end - start) / 1000),
      requests: requests.length,
      connections: this.connections.filter((c) => c.phase === phase).length,
      wsOpened: this.connections.filter(
        (c) => c.upgraded !== undefined && c.upgraded >= start && (c.upgraded < end || end === start),
      ).length,
      wsUpFraction: end > start ? up / (end - start) : 0,
      bytesUp: this.traffic[phase]?.up ?? 0,
      bytesDown: this.traffic[phase]?.down ?? 0,
      keepaliveFrames: this.frames.filter((f) => f.phase === phase && f.keepalive).length,
      byRequest,
    };
  }
}

/** Listens on a free port and forwards to `target`. Connections close only when a side closes them. */
export async function startProxy(target: string): Promise<{ url: string; recorder: Recorder; stop(): Promise<void> }> {
  const { hostname, port } = new URL(target);
  const recorder = new Recorder();
  const sockets = new Set<Socket>();
  const server = createServer((client) => {
    const upstream = createConnection({ host: hostname, port: Number(port) });
    const connection = recorder.connect();
    client.on('data', (d: Buffer) => connection.up(d));
    upstream.on('data', (d: Buffer) => connection.down(d));
    client.pipe(upstream);
    upstream.pipe(client);
    for (const [socket, other] of [
      [client, upstream],
      [upstream, client],
    ] as const) {
      sockets.add(socket);
      socket.on('error', () => other.destroy());
      socket.on('close', () => {
        connection.close();
        sockets.delete(socket);
        other.end();
      });
    }
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  return {
    url: `http://127.0.0.1:${(server.address() as AddressInfo).port}`,
    recorder,
    async stop() {
      for (const socket of sockets) socket.destroy();
      await new Promise((resolve) => server.close(resolve));
    },
  };
}
