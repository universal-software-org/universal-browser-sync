import { inject } from 'vitest';

import { SyncClient } from '@/api/client';
import { AccountKey, LoginKeys, RecoveryKey, generateSalt } from '@/crypto';
import { toBase64 } from '@/lib/bytes';
import type { Collection, Cursor, CursorStore, Incoming, Outgoing } from '@/sync/engine';

/** Minimum allowed Argon2 cost, so tests that don't exercise the UI flow stay fast. */
export const FAST_KDF = { m_cost: 19 * 1024, t_cost: 2, p_cost: 1 };
export const PASSPHRASE = 'correct horse battery staple';

export function serverUrl(): string {
  return inject('serverUrl');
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
export async function signupDevice(login = uniqueLogin()): Promise<TestDevice & { login: string }> {
  const salt = generateSalt();
  const keys = LoginKeys.derive(PASSPHRASE, salt, FAST_KDF.m_cost, FAST_KDF.t_cost, FAST_KDF.p_cost);
  const key = AccountKey.generate();
  const recovery = RecoveryKey.generate();
  const session = await new SyncClient(serverUrl()).signup({
    login,
    salt: toBase64(salt),
    kdf: FAST_KDF,
    auth_key: toBase64(keys.authKey()),
    wrapped_ak: toBase64(keys.wrapAccountKey(key)),
    wrapped_ak_recovery: toBase64(recovery.wrapAccountKey(key)),
    recovery_auth_key: toBase64(recovery.authKey()),
    invite: null,
    device: { name: 'test device', browser: 'firefox' },
  });
  return { login, key, deviceId: session.device_id, client: new SyncClient(serverUrl(), session.device_token) };
}

/** Logs in as an additional device of the same account. */
export async function addDevice(first: TestDevice & { login: string }): Promise<TestDevice> {
  const client = new SyncClient(serverUrl());
  const pre = await client.prelogin(first.login);
  const salt = Uint8Array.from(atob(pre.salt), (c) => c.charCodeAt(0));
  const keys = LoginKeys.derive(PASSPHRASE, salt, pre.kdf.m_cost, pre.kdf.t_cost, pre.kdf.p_cost);
  const session = await client.login({
    login: first.login,
    auth_key: toBase64(keys.authKey()),
    device: { name: 'second device', browser: 'chrome' },
  });
  const wrapped = Uint8Array.from(atob(session.wrapped_ak), (c) => c.charCodeAt(0));
  return { key: keys.unwrapAccountKey(wrapped), deviceId: session.device_id, client: client.withToken(session.device_token) };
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

/** A collection that records what it received and uploads whatever is queued. */
export class MemoryCollection implements Collection {
  readonly schema = 1;
  received: Incoming[] = [];
  pending: Outgoing[] = [];
  /** Runs just before outgoing records are collected, i.e. between pull and push. */
  beforeCollect?: () => Promise<void>;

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
}
