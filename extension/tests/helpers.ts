import { inject } from 'vitest';

import { decodeCbor } from '@/api/cbor';
import { SyncClient } from '@/api/client';
import { AccountKey, LoginKeys, RecoveryKey, generateSalt, unpackFrame } from '@/crypto';
import { toBase64 } from '@/lib/bytes';
import type { Collection, Cursor, CursorStore, Incoming, Outgoing, RecordApi } from '@/sync/engine';

import { DEV_ADMIN_TOKEN } from './dev-server';

/** Minimum allowed Argon2 cost, so tests that don't exercise the UI flow stay fast. */
export const FAST_KDF = { alg: 'argon2id', m_cost: 19 * 1024, t_cost: 2, p_cost: 1 };
/**
 * What clients create accounts with. The account manager refuses anything weaker from the
 * server, so accounts it will adopt need these.
 */
export const DEFAULT_KDF = { alg: 'argon2id', m_cost: 64 * 1024, t_cost: 3, p_cost: 1 };
export const PASSPHRASE = 'correct horse battery staple';

export function serverUrl(): string {
  return inject('serverUrl');
}

/** A request to the dev server's admin API. */
export async function admin(method: string, path: string, body?: BodyInit, contentType?: string): Promise<Response> {
  const headers: Record<string, string> = { authorization: `Bearer ${DEV_ADMIN_TOKEN}` };
  if (contentType) headers['content-type'] = contentType;
  const resp = await fetch(`${inject('adminUrl')}/admin/v1${path}`, { method, headers, body });
  if (!resp.ok) throw new Error(`admin ${method} ${path}: ${resp.status} ${await resp.text()}`);
  return resp;
}

export function freeze(login: string, frozen = true): Promise<Response> {
  return admin('PUT', `/accounts/${encodeURIComponent(login)}/frozen`, JSON.stringify({ frozen }), 'application/json');
}

/** Changes an account's limits: fields left out stay, `null` resets one to the server's default. */
export function setLimits(
  login: string,
  limits: {
    quota_bytes?: number | null;
    denied_collections?: string[] | null;
    retention_days?: number | null;
    max_file_bytes?: number | null;
  },
): Promise<Response> {
  return admin('PUT', `/accounts/${encodeURIComponent(login)}/limits`, JSON.stringify(limits), 'application/json');
}

/**
 * Moves an account "to" `cell` and back onto the same server: the dev server is the only one,
 * and it ignores a token's cell, so devices then carry on there with `cell` in their tokens.
 * `between` runs once the old tokens are answered with 421, before the account is back.
 */
export async function moveAccount(login: string, cell: string, between?: () => Promise<void>): Promise<void> {
  await freeze(login);
  const exported = await (await admin('GET', `/accounts/${encodeURIComponent(login)}/export`)).arrayBuffer();
  await admin('POST', `/accounts/${encodeURIComponent(login)}/moved`, JSON.stringify({ cell }), 'application/json');
  await between?.();
  await admin('POST', '/accounts/import', exported, 'application/cbor');
  await freeze(login, false);
}

export function uniqueLogin(): string {
  return `user-${crypto.randomUUID()}@example.com`;
}

export interface TestDevice {
  client: SyncClient;
  key: AccountKey;
  deviceId: string;
}

/** Creates an account through the raw API and returns its first device. */
export async function signupDevice(login = uniqueLogin(), kdf = FAST_KDF): Promise<TestDevice & { login: string }> {
  const salt = generateSalt();
  const keys = LoginKeys.derive(PASSPHRASE, salt, kdf.alg, kdf.m_cost, kdf.t_cost, kdf.p_cost);
  const key = AccountKey.generate();
  const recovery = RecoveryKey.generate();
  const session = await new SyncClient(serverUrl()).signup({
    login,
    salt: toBase64(salt),
    kdf,
    auth_key: toBase64(keys.authKey()),
    wrapped_ak: toBase64(keys.wrapAccountKey(key)),
    wrapped_ak_recovery: toBase64(recovery.wrapAccountKey(key)),
    recovery_auth_key: toBase64(recovery.authKey()),
    invite: null,
  });
  return { login, key, deviceId: session.device_id, client: new SyncClient(serverUrl(), session.device_token) };
}

/** Logs in as an additional device of the same account. */
export async function addDevice(first: { login: string }): Promise<TestDevice> {
  const client = new SyncClient(serverUrl());
  const pre = await client.prelogin(first.login);
  const salt = Uint8Array.from(atob(pre.salt), (c) => c.charCodeAt(0));
  const keys = LoginKeys.derive(PASSPHRASE, salt, pre.kdf.alg, pre.kdf.m_cost, pre.kdf.t_cost, pre.kdf.p_cost);
  const session = await client.login({
    login: first.login,
    auth_key: toBase64(keys.authKey()),
  });
  const wrapped = Uint8Array.from(atob(session.wrapped_ak), (c) => c.charCodeAt(0));
  return {
    key: keys.unwrapAccountKey(wrapped),
    deviceId: session.device_id,
    client: client.withToken(session.device_token),
  };
}

export function memoryCursors(): CursorStore & { all: Map<string, Cursor> } {
  const all = new Map<string, Cursor>();
  return {
    all,
    get: async (name) => all.get(name),
    set: async (name, cursor) => void all.set(name, cursor),
  };
}

export function memoryItem<T>(initial: T) {
  let value = initial;
  return { getValue: async () => value, setValue: async (v: T) => void (value = v) };
}

/** Like `memoryItem`, but as Chrome's storage does, objects come back with their keys in alphabetical order. */
export function chromeItem<T>(initial: T) {
  const sorted = (_: string, v: unknown) =>
    typeof v === 'object' && v !== null && !Array.isArray(v)
      ? Object.fromEntries(Object.entries(v).sort(([a], [b]) => (a < b ? -1 : 1)))
      : v;
  let value = JSON.stringify(initial, sorted);
  return {
    getValue: async () => JSON.parse(value) as T,
    setValue: async (v: T) => void (value = JSON.stringify(v, sorted)),
  };
}

/** A collection that records what it received and uploads whatever is queued. */
/** Passes requests on to `api`; after `forget()`, reads behave as if the server
 *  had purged every tombstone written so far. */
export function forgettingTombstones(api: RecordApi) {
  let forgotten = false;
  const wrapped: RecordApi = {
    getRecords: async (collection, query) => {
      const page = await api.getRecords(collection, query);
      if (!forgotten) return page;
      return {
        ...page,
        records: page.records.filter((r) => !r.deleted),
        tombstones_purged_until: page.last_modified,
      };
    },
    uploadRecords: (collection, records, since) => api.uploadRecords(collection, records, since),
  };
  return { api: wrapped, forget: () => void (forgotten = true) };
}

/** Passes requests on to `api`; after `restore(until, through)`, reads behave
 *  as if the server had been restored from a backup taken at `until`: a new
 *  epoch, and the records written from then up to `through` lost. */
export function restorableServer(api: RecordApi) {
  let restored: { epoch: string; until: number; through: number } | undefined;
  const wrapped: RecordApi = {
    getRecords: async (collection, query) => {
      const page = await api.getRecords(collection, query);
      if (!restored) return page;
      const { epoch, until, through } = restored;
      return {
        ...page,
        epoch,
        restored_until: until,
        records: page.records.filter((r) => r.modified <= until || r.modified > through),
      };
    },
    uploadRecords: (collection, records, since) => api.uploadRecords(collection, records, since),
  };
  return {
    api: wrapped,
    restore: (until: number, through: number) => void (restored = { epoch: crypto.randomUUID(), until, through }),
  };
}

export class MemoryCollection implements Collection {
  readonly schema = 1;
  received: Incoming[] = [];
  pending: Outgoing[] = [];
  /** The live IDs passed to each `reconcile`, sorted. */
  reconciled: string[][] = [];
  /** The deleted IDs passed to each `reconcile`, sorted. */
  reconciledDeleted: string[][] = [];
  /** Runs just before outgoing records are collected, i.e. between pull and push. */
  beforeCollect?: () => Promise<void>;
  /** How often the server was found restored; `onForget` re-queues what was lost. */
  forgets = 0;
  onForget?: () => void;

  constructor(readonly name: string) {}

  async applyIncoming(records: Incoming[]): Promise<void> {
    this.received.push(...records);
  }

  async collectOutgoing(): Promise<Outgoing[]> {
    await this.beforeCollect?.();
    return this.pending;
  }

  async onUploaded(records: Outgoing[]): Promise<void> {
    const done = new Set(records.map((r) => r.id));
    this.pending = this.pending.filter((r) => !done.has(r.id));
  }

  async reconcile(live: Set<string>, deleted: Set<string>): Promise<void> {
    this.reconciled.push([...live].sort());
    this.reconciledDeleted.push([...deleted].sort());
  }

  async forgetRemote(): Promise<void> {
    this.forgets += 1;
    this.onForget?.();
  }
}

/** What a client sent on its push channel: its login is packed, small messages are JSON. */
export function pushed(data: string | ArrayBuffer | Uint8Array): Record<string, unknown> {
  if (typeof data === 'string') return JSON.parse(data) as Record<string, unknown>;
  return decodeCbor(unpackFrame(new Uint8Array(data as ArrayBuffer))!) as Record<string, unknown>;
}
