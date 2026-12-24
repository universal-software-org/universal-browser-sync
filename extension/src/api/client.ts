// Typed client for the sync server. JSON endpoints go through openapi-fetch
// with types generated from the server's OpenAPI document; record endpoints
// speak CBOR so ciphertext travels as raw bytes.
import createClient from 'openapi-fetch';

import { browser } from 'wxt/browser';

import { initCrypto } from '@/crypto';
import { isCell, splitToken } from '@/lib/cell';
import { parseVersion } from '@/lib/version';

import { decodeCbor, encodeCbor } from './cbor';
import type { components, paths } from './schema';

type Schemas = components['schemas'];

// The OpenAPI document describes binary fields as strings; over CBOR they are bytes.
export type ServerRecord = Omit<Schemas['Record'], 'payload'> & { payload: Uint8Array };
export type RecordUpload = Omit<Schemas['RecordUpload'], 'payload' | 'ttl_secs'> & {
  payload: Uint8Array;
  ttl_secs: number | null;
};
/** Records for one of the collections of an upload to several. */
export interface CollectionUpload {
  collection: string;
  /** As `ifUnmodifiedSince`. */
  since?: number;
  records: RecordUpload[];
}
export type RecordPage = Omit<Schemas['RecordPage'], 'records'> & { records: ServerRecord[] };
/** A small write the push channel sent along (`RecordChange` in Rust): `page` is what a pull from `since` would get. */
export interface RecordChange {
  collection: string;
  since: number;
  page: RecordPage;
}
export type RecordQuery = NonNullable<paths['/v1/collections/{name}']['get']['parameters']['query']>;
export type UploadResult = Schemas['UploadResult'];
export type CollectionInfo = Schemas['CollectionInfo'];
export type SessionResponse = Schemas['SessionResponse'];
export type SignupRequest = Schemas['SignupRequest'];
export type LoginRequest = Schemas['LoginRequest'];
export type PreloginResponse = Schemas['PreloginResponse'];
export type Device = Schemas['Device'];
export type Command = Omit<Schemas['Command'], 'payload'> & { payload: Uint8Array };
export type StateResponse = {
  collections: CollectionInfo[];
  /** Left out if we named its tag as the one we know. */
  identity?: { account: AccountKeys; devices: Device[] };
  /** Names the account's current keys and device list. */
  identity_tag: string;
  epoch: string;
  /** Commands waiting for this device, oldest first. */
  commands: Command[];
  usage: Schemas['AccountUsage'];
};
export type AccountKeys = Schemas['AccountKeys'];
export type NewPassphrase = Schemas['NewPassphrase'];
export type PairingOffer = Schemas['PairingOffer'];
export type PairingOffered = Schemas['PairingOffered'];
export type PairingJoin = Schemas['PairingJoin'];
export type PairingJoined = Schemas['PairingJoined'];
export type PairingStatus = Schemas['PairingStatus'];
export type PairingResult = Schemas['PairingResult'];

/** The protocol generation (`/v1`) this client speaks. The server reports its own at `/v1/info`. */
export const SUPPORTED_API = 1;

/** Sent with every request so a server that has outgrown this client can say so (426). */
export function clientHeader(): string | null {
  try {
    const version = browser.runtime.getManifest().version;
    return parseVersion(version) ? `extension/${version}` : null;
  } catch {
    return null;
  }
}

/** A request that gets no answer in this long is abandoned, so a half-dead connection can't hang a sync. */
const REQUEST_TIMEOUT_MS = 30_000;
/** Uploads can be megabytes on a slow link. */
const UPLOAD_TIMEOUT_MS = 120_000;

/** `fetch` that gives up after `ms` (and still honours the caller's own abort signal). */
/**
 * Every API request skips the HTTP cache. The server marks its responses `no-store`, but Firefox
 * still holds them in memory for a while, so receiving a file grew the browser by the file's size.
 */
const NO_CACHE: RequestInit = { cache: 'no-store' };

export function withTimeout(base: typeof fetch, ms: number): typeof fetch {
  return (input, init) => {
    const own = init?.signal ?? (input instanceof Request ? input.signal : undefined);
    const timeout = AbortSignal.timeout(ms);
    return base(input, { ...init, signal: own ? AbortSignal.any([own, timeout]) : timeout });
  };
}

/**
 * True for "could not reach the server": no network, DNS or TLS failure, or a timeout.
 * Matches the message too, because browsers all throw a bare TypeError and a real bug can also be one.
 */
export function isNetworkError(err: unknown): boolean {
  if (err instanceof ApiError) return false;
  if (err instanceof DOMException) return err.name === 'TimeoutError' || err.name === 'AbortError';
  return (
    err instanceof TypeError &&
    /failed to fetch|networkerror|network request failed|load failed|fetch failed/i.test(err.message)
  );
}

/**
 * The push channel's URL. It names the token's cell, since the token itself only goes in the
 * first message and a router in front of several cells has to pick one before that.
 */
export function pushUrl(baseUrl: string, token?: string): string {
  const url = `${baseUrl.replace(/\/+$/, '').replace(/^http/, 'ws')}/v1/ws`;
  const cell = token ? splitToken(token)?.cell : undefined;
  return cell ? `${url}?cell=${cell}` : url;
}

export class ApiError extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
    /** With `account_moved`: the cell the account is on now. */
    readonly cell?: string,
  ) {
    super(message || code || `HTTP ${status}`);
    this.name = 'ApiError';
  }
}

/**
 * The server no longer accepts this device's token: the device was removed, or its account
 * deleted. Only the server's own `unauthorized` code counts; a proxy in front of it may answer
 * 401 too (an expired Cloudflare Access session, say), and a wrong passphrase is
 * `invalid_credentials`.
 */
export function isRevoked(err: unknown): boolean {
  return err instanceof ApiError && err.status === 401 && err.code === 'unauthorized';
}

/**
 * The account moved to another cell (see `lib/cell.ts`). The device carries on with the same
 * token secret behind the new cell, which `cell` names.
 */
export function isMoved(err: unknown): err is ApiError & { cell: string } {
  return err instanceof ApiError && err.status === 421 && err.code === 'account_moved' && isCell(err.cell ?? '');
}

/** The account is being moved to another cell; writes resume within seconds. */
export function isMoving(err: unknown): boolean {
  return err instanceof ApiError && err.status === 503 && err.code === 'account_moving';
}

/** The account's limits don't let this collection grow (see `AccountUsage.denied_collections`). */
export function isCollectionDenied(err: unknown): boolean {
  return err instanceof ApiError && err.status === 403 && err.code === 'collection_denied';
}

/** The server rejected this client as older than its `min_client` (HTTP 426). */
export function isClientTooOld(err: unknown): boolean {
  return err instanceof ApiError && err.status === 426 && err.code === 'client_too_old';
}

type ErrorJson = { error?: string; message?: string; cell?: string };

function apiError(status: number, body: ErrorJson): ApiError {
  return new ApiError(status, body.error ?? '', body.message ?? '', body.cell);
}

async function toApiError(resp: Response): Promise<ApiError> {
  await initCrypto(); // `isMoved` and `isCell` run on what this returns
  const body = await readCapped(resp, MAX_ERROR_BYTES)
    .then((bytes) => JSON.parse(new TextDecoder().decode(bytes)) as unknown)
    .catch(() => ({}));
  return apiError(resp.status, (body ?? {}) as ErrorJson);
}

// The largest response bodies the client reads, so a hostile or broken server can't exhaust the
// extension's memory with an endless one. Each is well above what a server sends: its own limits
// (`ubs_server::config::Limits`) are fixed.
const MAX_ERROR_BYTES = 64 * 1024;
/** JSON replies: device lists, account details, pairing messages. */
const MAX_JSON_BYTES = 4 * 1024 * 1024;
/**
 * A page of records. Pages hold up to 1,000 records by default, and nothing the extension writes is
 * near the server's 256 KiB per record: a page of the largest bookmarks is about 10 MiB, and every
 * tabs record of a full account about the same.
 */
const MAX_PAGE_BYTES = 64 * 1024 * 1024;
/** Waiting commands: the server keeps at most 8 MiB of them per account. */
const MAX_COMMANDS_BYTES = 16 * 1024 * 1024;
/** One sealed file chunk: 1 MiB (`FILE_CHUNK_LEN`) and 41 bytes of envelope. */
const MAX_CHUNK_BYTES = 1024 * 1024 + 64;

/** A response body was larger than the client accepts for that request. */
export class ResponseTooLargeError extends Error {
  constructor(readonly max: number) {
    super(`The server sent a reply larger than ${max} bytes`);
    this.name = 'ResponseTooLargeError';
  }
}

/** Reads `resp`'s body, failing as soon as it passes `max` bytes instead of buffering all of it. */
export async function readCapped(resp: Response, max: number): Promise<Uint8Array> {
  if (Number(resp.headers.get('Content-Length')) > max) {
    await resp.body?.cancel().catch(() => {});
    throw new ResponseTooLargeError(max);
  }
  if (!resp.body) return new Uint8Array();
  const reader = resp.body.getReader();
  const parts: Uint8Array[] = [];
  let length = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    length += value.byteLength;
    if (length > max) {
      await reader.cancel().catch(() => {});
      throw new ResponseTooLargeError(max);
    }
    parts.push(value);
  }
  const bytes = new Uint8Array(length);
  let offset = 0;
  for (const part of parts) {
    bytes.set(part, offset);
    offset += part.byteLength;
  }
  return bytes;
}

/** `resp` with its body read through `readCapped`, for code that reads the body itself. */
async function capped(resp: Response, max: number): Promise<Response> {
  // These statuses can't carry a body, and `new Response` refuses one.
  if (!resp.body || [204, 205, 304].includes(resp.status)) return resp;
  const body = await readCapped(resp, max);
  return new Response(body as Uint8Array<ArrayBuffer>, {
    status: resp.status,
    statusText: resp.statusText,
    headers: resp.headers,
  });
}

export class SyncClient {
  private readonly json;

  /**
   * `onUnauthorized` runs when the server rejects `token` (see `isRevoked`), `onMoved` when it
   * says the account moved to another cell (see `isMoved`). `transport` makes the requests.
   */
  constructor(
    readonly baseUrl: string,
    readonly token?: string,
    private readonly onUnauthorized?: () => void,
    private readonly onMoved?: (cell: string) => void,
    private readonly transport: typeof fetch = (input, init) => fetch(input, init),
  ) {
    this.json = createClient<paths>({
      baseUrl: baseUrl.replace(/\/+$/, ''),
      fetch: async (request) =>
        capped(await withTimeout(this.transport, REQUEST_TIMEOUT_MS)(request, NO_CACHE), MAX_JSON_BYTES),
    });
    this.json.use({
      onRequest: ({ request }) => {
        const client = clientHeader();
        if (client) request.headers.set('X-UBS-Client', client);
        if (token) request.headers.set('Authorization', `Bearer ${token}`);
        return request;
      },
    });
  }

  withToken(token: string): SyncClient {
    return new SyncClient(this.baseUrl, token);
  }

  private async unwrap<T>(call: Promise<{ data?: T; error?: unknown; response: Response }>): Promise<T> {
    // openapi-fetch has already consumed the body; the parsed error is in `error`.
    const { data, error, response } = await call;
    if (!response.ok) {
      await initCrypto(); // `isMoved` and `isCell` run on what this throws
      throw this.failed(apiError(response.status, (error ?? {}) as ErrorJson));
    }
    return data as T;
  }

  private failed(err: ApiError): ApiError {
    if (this.token && isRevoked(err)) this.onUnauthorized?.();
    if (this.token && isMoved(err)) this.onMoved?.(err.cell);
    return err;
  }

  info(): Promise<Schemas['ServerInfo']> {
    return this.unwrap(this.json.GET('/v1/info'));
  }

  prelogin(login: string): Promise<PreloginResponse> {
    return this.unwrap(this.json.POST('/v1/auth/prelogin', { body: { login } }));
  }

  signup(body: SignupRequest): Promise<SessionResponse> {
    return this.unwrap(this.json.POST('/v1/accounts', { body }));
  }

  login(body: LoginRequest): Promise<SessionResponse> {
    return this.unwrap(this.json.POST('/v1/auth/login', { body }));
  }

  usage(): Promise<Schemas['AccountUsage']> {
    return this.unwrap(this.json.GET('/v1/accounts/usage'));
  }

  async deleteAccount(authKey: string): Promise<void> {
    await this.unwrap(this.json.DELETE('/v1/accounts', { body: { auth_key: authKey } }));
  }

  me(): Promise<AccountKeys> {
    return this.unwrap(this.json.GET('/v1/accounts/me'));
  }

  async changePassphrase(currentAuthKey: string, next: NewPassphrase, revokeOtherDevices = false): Promise<void> {
    await this.unwrap(
      this.json.POST('/v1/accounts/passphrase', {
        body: { current_auth_key: currentAuthKey, new: next, revoke_other_devices: revokeOtherDevices },
      }),
    );
  }

  recoverStart(login: string, recoveryAuthKey: string): Promise<Schemas['RecoverStartResponse']> {
    return this.unwrap(
      this.json.POST('/v1/auth/recover/start', { body: { login, recovery_auth_key: recoveryAuthKey } }),
    );
  }

  recoverFinish(body: Schemas['RecoverFinishRequest']): Promise<SessionResponse> {
    return this.unwrap(this.json.POST('/v1/auth/recover/finish', { body }));
  }

  /** Signed-in device: opens a pairing for a new device to join. */
  pairingOffer(body: PairingOffer): Promise<PairingOffered> {
    return this.unwrap(this.json.POST('/v1/pairing', { body }));
  }

  /** New device: `joinToken` comes from the pairing code. */
  pairingJoin(channel: string, joinToken: string, body: PairingJoin): Promise<PairingJoined> {
    return this.unwrap(
      this.json.POST('/v1/pairing/{id}/join', {
        params: { path: { id: channel }, header: { 'X-Pairing-Join': joinToken } },
        body,
      }),
    );
  }

  /** Signed-in device: sends its public key once a joiner has committed to theirs. */
  async pairingRespond(channel: string, publicKey: string): Promise<void> {
    await this.unwrap(
      this.json.POST('/v1/pairing/{id}/respond', {
        params: { path: { id: channel } },
        body: { public_key: publicKey },
      }),
    );
  }

  /** New device: reveals the key it committed to, after receiving the offering device's. */
  async pairingReveal(channel: string, token: string, publicKey: string): Promise<void> {
    await this.unwrap(
      this.json.POST('/v1/pairing/{id}/reveal', {
        params: { path: { id: channel }, header: { 'X-Pairing-Token': token } },
        body: { public_key: publicKey },
      }),
    );
  }

  pairingStatus(channel: string): Promise<PairingStatus> {
    return this.unwrap(this.json.GET('/v1/pairing/{id}', { params: { path: { id: channel } } }));
  }

  async pairingComplete(channel: string, sealed: string, replaces?: string): Promise<void> {
    await this.unwrap(
      this.json.POST('/v1/pairing/{id}/complete', {
        params: { path: { id: channel } },
        body: { sealed, replaces },
      }),
    );
  }

  async pairingCancel(channel: string): Promise<void> {
    await this.unwrap(this.json.DELETE('/v1/pairing/{id}', { params: { path: { id: channel } } }));
  }

  /** New device: `token` is the device token it made for itself. */
  pairingResult(channel: string, token: string): Promise<PairingResult> {
    return this.unwrap(
      this.json.GET('/v1/pairing/{id}/result', {
        params: { path: { id: channel }, header: { 'X-Pairing-Token': token } },
      }),
    );
  }

  devices(): Promise<Device[]> {
    return this.unwrap(this.json.GET('/v1/devices'));
  }

  /** Every collection's last-modified time, in one request. */
  collections(): Promise<CollectionInfo[]> {
    return this.unwrap(this.json.GET('/v1/collections'));
  }

  /** Everything a full sync asks before it moves records. `known`: the `identity_tag` of the last state taken over. */
  state(known?: string | null): Promise<StateResponse> {
    return this.cbor(known ? `/state?known=${known}` : '/state', {}, MAX_COMMANDS_BYTES);
  }

  /** `meta`: base64 of the device's name and browser, sealed under the account key. */
  async setDeviceMeta(id: string, meta: string): Promise<void> {
    await this.unwrap(this.json.PATCH('/v1/devices/{id}', { params: { path: { id } }, body: { meta } }));
  }

  async revokeDevice(id: string): Promise<void> {
    await this.unwrap(this.json.DELETE('/v1/devices/{id}', { params: { path: { id } } }));
  }

  /** Fetches a /v1 path with auth, throwing ApiError on non-2xx. */
  private async raw(path: string, init: RequestInit = {}): Promise<Response> {
    const headers = new Headers(init.headers);
    if (this.token) headers.set('Authorization', `Bearer ${this.token}`);
    const client = clientHeader();
    if (client) headers.set('X-UBS-Client', client);
    const timeout = init.body ? UPLOAD_TIMEOUT_MS : REQUEST_TIMEOUT_MS;
    const resp = await withTimeout(this.transport, timeout)(`${this.baseUrl.replace(/\/+$/, '')}/v1${path}`, {
      ...NO_CACHE,
      ...init,
      headers,
    });
    if (!resp.ok) throw this.failed(await toApiError(resp));
    return resp;
  }

  private async cbor<T>(path: string, init: RequestInit = {}, max = MAX_JSON_BYTES): Promise<T> {
    const resp = await this.raw(path, init);
    return decodeCbor(await readCapped(resp, max)) as T;
  }

  private cborBody(value: unknown): RequestInit {
    return {
      method: 'POST',
      headers: { 'Content-Type': 'application/cbor' },
      body: encodeCbor(value),
    };
  }

  /** Queues an encrypted command for another device; returns the command ID. */
  async sendCommand(targetDevice: string, payload: Uint8Array): Promise<string> {
    // CBOR request (raw ciphertext), JSON response.
    const resp = await this.raw(`/devices/${encodeURIComponent(targetDevice)}/commands`, this.cborBody({ payload }));
    const body = new TextDecoder().decode(await readCapped(resp, MAX_JSON_BYTES));
    return (JSON.parse(body) as Schemas['CommandCreated']).id;
  }

  /** Commands waiting for this device, oldest first. */
  commands(): Promise<Command[]> {
    return this.cbor('/commands', {}, MAX_COMMANDS_BYTES);
  }

  async ackCommand(id: string): Promise<void> {
    await this.unwrap(this.json.DELETE('/v1/commands/{id}', { params: { path: { id } } }));
  }

  /** Reserves room for a file to `targetDevice`; it counts against the quota until deleted. */
  createBlob(targetDevice: string, size: number): Promise<Schemas['BlobCreated']> {
    return this.unwrap(
      this.json.POST('/v1/devices/{id}/blobs', { params: { path: { id: targetDevice } }, body: { size } }),
    );
  }

  /** Uploads one sealed chunk of this device's own blob; true once it was the last one missing. */
  async putBlobChunk(id: string, index: number, sealed: Uint8Array): Promise<boolean> {
    const resp = await this.raw(`/blobs/${encodeURIComponent(id)}/chunks/${index}`, {
      method: 'PUT',
      headers: { 'Content-Type': 'application/octet-stream' },
      body: sealed as Uint8Array<ArrayBuffer>,
    });
    return resp.status === 201;
  }

  /** One sealed chunk of a complete blob sent to this device. */
  async getBlobChunk(id: string, index: number): Promise<Uint8Array> {
    const resp = await this.raw(`/blobs/${encodeURIComponent(id)}/chunks/${index}`);
    return readCapped(resp, MAX_CHUNK_BYTES);
  }

  async deleteBlob(id: string): Promise<void> {
    await this.unwrap(this.json.DELETE('/v1/blobs/{id}', { params: { path: { id } } }));
  }

  /** WebSocket URL of the push channel. */
  pushUrl(): string {
    return pushUrl(this.baseUrl, this.token);
  }

  getRecords(collection: string, query: RecordQuery): Promise<RecordPage> {
    const params = new URLSearchParams({ since: String(query.since ?? 0) });
    if (query.after_id != null) params.set('after_id', query.after_id);
    if (query.limit != null) params.set('limit', String(query.limit));
    if (query.order != null) params.set('order', query.order);
    return this.cbor(`/collections/${encodeURIComponent(collection)}?${params}`, {}, MAX_PAGE_BYTES);
  }

  uploadRecords(collection: string, records: RecordUpload[], ifUnmodifiedSince?: number): Promise<UploadResult> {
    const headers: Record<string, string> = { 'Content-Type': 'application/cbor' };
    if (ifUnmodifiedSince !== undefined) headers['X-If-Unmodified-Since'] = String(ifUnmodifiedSince);
    const init = this.cborBody(records);
    return this.cbor(`/collections/${encodeURIComponent(collection)}`, { ...init, headers });
  }

  /** Uploads to several collections: to all of them or, if the server refuses any, to none. */
  uploadCollections(uploads: CollectionUpload[]): Promise<UploadResult[]> {
    // cbor-x writes a number past 32 bits as a float, which the server doesn't take for a timestamp.
    const body = uploads.map(({ since, ...rest }) => (since === undefined ? rest : { ...rest, since: BigInt(since) }));
    return this.cbor('/collections', { ...this.cborBody(body), headers: { 'Content-Type': 'application/cbor' } });
  }
}
