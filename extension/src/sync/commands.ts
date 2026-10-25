// Commands to another device: open a tab, or save a file (see `files.ts`).
//
// A command is JSON encrypted under the account's "commands" key with the
// *target* device ID as the record ID, so the server cannot redirect it to
// another device. Each carries a random ID; receivers remember the IDs they
// have handled so a replayed command does nothing. The Rust client
// (`ubs_client::DeviceCommand`) produces the same format.
import type { Command } from '@/api/client';
import type { AccountKey } from '@/crypto';
import { decodeJson, encodeJson } from '@/lib/bytes';
import { isSyncableUrl } from '@/collections/tabs';

export const COMMANDS_COLLECTION = 'commands';
export const COMMAND_SCHEMA = 1;
/** Matches the server's command TTL, plus slack for clock skew. */
const MAX_AGE_MS = 15 * 24 * 3600 * 1000;
const MAX_FUTURE_MS = 24 * 3600 * 1000;
const SEEN_LIMIT = 500;

export interface OpenTabCommand {
  kind: 'openTab';
  /** Random per command; used to drop replays. */
  id: string;
  url: string;
  title: string;
  senderDeviceId: string;
  senderName: string;
  /** Milliseconds since the epoch, set by the sender. */
  sent: number;
}

/** "Save this file": a blob on the server and the key its chunks are sealed with. */
export interface FileCommand {
  kind: 'file';
  id: string;
  blobId: string;
  name: string;
  /** Plaintext bytes. */
  size: number;
  mime: string;
  /** The file key, base64. */
  key: string;
  senderDeviceId: string;
  senderName: string;
  sent: number;
}

export type DeviceCommand = OpenTabCommand | FileCommand;

/** No server allows larger files (`MAX_FILE_BYTES_CEILING`). */
export const MAX_FILE_BYTES = 2 * 1024 * 1024 * 1024;
const MAX_FILE_NAME = 255;

export interface CommandApi {
  sendCommand(targetDevice: string, payload: Uint8Array): Promise<string>;
  commands(): Promise<Command[]>;
  ackCommand(id: string): Promise<void>;
}

export function encryptCommand(key: AccountKey, targetDevice: string, command: DeviceCommand): Uint8Array {
  const keys = key.collection(COMMANDS_COLLECTION);
  try {
    return keys.encrypt(targetDevice, COMMAND_SCHEMA, encodeJson(command));
  } finally {
    keys.free();
  }
}

/** Validates a tab and seals it as an open-tab command for `targetDevice`. */
export function buildTabCommand(
  key: AccountKey,
  sender: { deviceId: string; deviceName: string },
  targetDevice: string,
  tab: { url: string; title: string },
  now = Date.now(),
): Uint8Array {
  if (!isSyncableUrl(tab.url)) throw new Error('Only web pages (http/https) can be sent');
  const command: OpenTabCommand = {
    kind: 'openTab',
    id: crypto.randomUUID(),
    url: tab.url,
    title: (tab.title || tab.url).slice(0, 300),
    senderDeviceId: sender.deviceId,
    senderName: sender.deviceName,
    sent: now,
  };
  return encryptCommand(key, targetDevice, command);
}

export async function sendTab(
  api: CommandApi,
  key: AccountKey,
  sender: { deviceId: string; deviceName: string },
  targetDevice: string,
  tab: { url: string; title: string },
  now = Date.now(),
): Promise<void> {
  await api.sendCommand(targetDevice, buildTabCommand(key, sender, targetDevice, tab, now));
}

/** Validates a decrypted open-tab command, keeping only the fields we use. */
export function parseOpenTab(data: unknown, now: number): OpenTabCommand | null {
  if (typeof data !== 'object' || data === null) return null;
  const d = data as Record<string, unknown>;
  if (d.kind !== 'openTab' || typeof d.id !== 'string' || d.id.length === 0 || d.id.length > 64) return null;
  if (typeof d.url !== 'string' || !isSyncableUrl(d.url)) return null;
  if (typeof d.sent !== 'number' || d.sent < now - MAX_AGE_MS || d.sent > now + MAX_FUTURE_MS) return null;
  return {
    kind: 'openTab',
    id: d.id,
    url: d.url,
    title: typeof d.title === 'string' ? d.title.slice(0, 300) : d.url,
    senderDeviceId: typeof d.senderDeviceId === 'string' ? d.senderDeviceId : '',
    senderName: typeof d.senderName === 'string' ? d.senderName.slice(0, 64) : 'another device',
    sent: d.sent,
  };
}

/** Validates a decrypted file command, keeping only the fields we use. */
export function parseFile(data: unknown, now: number): FileCommand | null {
  if (typeof data !== 'object' || data === null) return null;
  const d = data as Record<string, unknown>;
  const text = (v: unknown, max: number) => typeof v === 'string' && v.length > 0 && v.length <= max;
  if (d.kind !== 'file' || !text(d.id, 64) || !text(d.blobId, 64) || !text(d.name, MAX_FILE_NAME)) return null;
  if (!Number.isSafeInteger(d.size) || (d.size as number) < 0 || (d.size as number) > MAX_FILE_BYTES) return null;
  // 32 bytes in base64.
  if (typeof d.key !== 'string' || d.key.length !== 44) return null;
  if (typeof d.sent !== 'number' || d.sent < now - MAX_AGE_MS || d.sent > now + MAX_FUTURE_MS) return null;
  return {
    kind: 'file',
    id: d.id as string,
    blobId: d.blobId as string,
    name: d.name as string,
    size: d.size as number,
    mime: typeof d.mime === 'string' ? d.mime.slice(0, 100) : '',
    key: d.key,
    senderDeviceId: typeof d.senderDeviceId === 'string' ? d.senderDeviceId : '',
    senderName: typeof d.senderName === 'string' ? d.senderName.slice(0, 64) : 'another device',
    sent: d.sent,
  };
}

function parseCommand(data: unknown, now: number): DeviceCommand | null {
  return parseOpenTab(data, now) ?? parseFile(data, now);
}

interface Item<T> {
  getValue(): Promise<T>;
  setValue(value: T): Promise<void>;
}

export interface ProcessResult {
  opened: number;
  /** Files handed on to be saved. */
  files: number;
  /** Dropped as undecryptable, invalid or already handled. */
  rejected: number;
}

export class CommandProcessor {
  private running: Promise<ProcessResult> | undefined;

  constructor(
    private readonly deps: {
      api: CommandApi;
      key: AccountKey;
      deviceId: string;
      seen: Item<string[]>;
      openTab(command: OpenTabCommand): Promise<void>;
      /** Takes the command as it arrived, still sealed, as well as opened. */
      receiveFile(command: FileCommand, sealed: Uint8Array): Promise<void>;
      now?(): number;
    },
  ) {}

  /** Handles every waiting command. Concurrent calls share one run. */
  process(): Promise<ProcessResult> {
    this.running ??= this.run().finally(() => (this.running = undefined));
    return this.running;
  }

  private async run(): Promise<ProcessResult> {
    const result: ProcessResult = { opened: 0, files: 0, rejected: 0 };
    const pending = await this.deps.api.commands();
    if (pending.length === 0) return result;
    const now = (this.deps.now ?? Date.now)();
    const seen = new Set(await this.deps.seen.getValue());
    const keys = this.deps.key.collection(COMMANDS_COLLECTION);
    try {
      for (const c of pending) {
        let command: DeviceCommand | null = null;
        try {
          // Fails if the command was encrypted for a different device.
          command = parseCommand(decodeJson(keys.decrypt(this.deps.deviceId, COMMAND_SCHEMA, c.payload)), now);
        } catch {
          command = null;
        }
        if (command && !seen.has(command.id)) {
          seen.add(command.id);
          // Remember before acting, so a crash mid-way can't open a tab twice.
          await this.deps.seen.setValue([...seen].slice(-SEEN_LIMIT));
          if (command.kind === 'openTab') {
            await this.deps.openTab(command);
            result.opened += 1;
          } else {
            await this.deps.receiveFile(command, c.payload);
            result.files += 1;
          }
        } else {
          result.rejected += 1;
        }
        // Acknowledge everything handled, including rejects, so nothing loops forever.
        await this.deps.api.ackCommand(c.id);
      }
    } finally {
      keys.free();
    }
    return result;
  }
}
