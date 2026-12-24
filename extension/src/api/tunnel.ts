// API requests over the push channel's WebSocket (`TunnelRequest` in Rust), so a browser keeps one
// connection instead of opening more beside it. The server treats them as the same request over HTTP.

/** What a request needs besides the token, which the channel already proved. */
export interface TunnelRequest {
  method: string;
  /** Starts with `/v1/`; includes the query. */
  path: string;
  /** `X-If-Unmodified-Since`. */
  since?: number;
  /** The body is JSON rather than CBOR. */
  json?: true;
  body?: Uint8Array;
}

export interface TunnelReply {
  /** 0: the server can't answer this one here. */
  status: number;
  body: Uint8Array;
}

export interface Tunnel {
  /** Whether the connection is up and was heard from lately, so a request on it isn't likely to hang. */
  readonly usable: boolean;
  /** Fails like `fetch` does when the connection is lost before the answer. */
  request(request: TunnelRequest): Promise<TunnelReply>;
}

/** Below the server's limit on a frame (`MAX_TUNNEL_REQUEST`), with room for the rest of the request. */
const MAX_BODY = 120 * 1024;
const NO_BODY = [204, 205, 304];

/**
 * `fetch` for the API at `baseUrl` that goes through `tunnel()` while it is usable. Files don't:
 * their chunks would hold everything else up. A read whose answer was too large or got lost is
 * asked again over HTTP; anything else that got lost fails, as it may have been carried out.
 */
export function tunnelledFetch(baseUrl: string, tunnel: () => Tunnel | undefined, base: typeof fetch): typeof fetch {
  const root = baseUrl.replace(/\/+$/, '');
  return async (input, init) => {
    const channel = tunnel();
    const request = new Request(input, init);
    const path = request.url.startsWith(`${root}/v1/`) ? request.url.slice(root.length) : undefined;
    if (!channel?.usable || path === undefined || path.startsWith('/v1/blobs/')) return base(request);
    const body = new Uint8Array(await request.clone().arrayBuffer());
    if (body.length > MAX_BODY) return base(request);
    const since = request.headers.get('X-If-Unmodified-Since');
    try {
      const reply = await channel.request({
        method: request.method,
        path,
        ...(since !== null && { since: Number(since) }),
        ...(request.headers.get('Content-Type')?.startsWith('application/json') && { json: true }),
        ...(body.length > 0 && { body }),
      });
      if (reply.status !== 0) {
        const content = NO_BODY.includes(reply.status) ? null : (reply.body as Uint8Array<ArrayBuffer>);
        return new Response(content, { status: reply.status });
      }
    } catch (err) {
      if (request.method !== 'GET') throw err;
    }
    return base(request);
  };
}
