// Commands to another device: open a tab, save a file (see `files.ts`), or a receipt telling
// the sender what became of one of those.
//
// A command is JSON encrypted under the account's "commands" key with the
// *target* device ID as the record ID, so the server cannot redirect it to
// another device. Each carries a random ID; receivers remember the IDs they
// have handled so a replayed command does nothing. The Rust client
// (`ubs_client::DeviceCommand`) produces the same format.
import { TAB_TITLE_MAX } from '@/lib/limits';
import { ApiError, type Command } from '@/api/client';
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

/** What became of a tab or file at the device it was sent to. */
export type ReceiptStatus = 'opened' | 'received' | 'saved' | 'refused' | 'failed';
const RECEIPT_STATUSES: readonly string[] = ['opened', 'received', 'saved', 'refused', 'failed'];

/**
 * Sent back to the sender of a tab or file: `ref` is that command's ID. A tab is `opened`; a
 * file is `saved`, or `received` and later `saved` where the user saves it from a page, or
 * `refused` (receiving is off) or `failed` (it couldn't be saved). Nothing answers a receipt.
 */
export interface ReceiptCommand {
  kind: 'receipt';
  id: string;
  ref: string;
  status: ReceiptStatus;
  senderDeviceId: string;
  senderName: string;
  sent: number;
}

export type DeviceCommand = OpenTabCommand | FileCommand | ReceiptCommand;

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

/** Validates a tab and seals it as an open-tab command for `targetDevice`; `id` is the command's. */
export function buildTabCommand(
  key: AccountKey,
  sender: { deviceId: string; deviceName: string },
  targetDevice: string,
  tab: { url: string; title: string },
  now = Date.now(),
): { id: string; payload: Uint8Array } {
  if (!isSyncableUrl(tab.url)) throw new Error('Only web pages (http/https) can be sent');
  const command: OpenTabCommand = {
    kind: 'openTab',
    id: crypto.randomUUID(),
    url: tab.url,
    title: (tab.title || tab.url).slice(0, TAB_TITLE_MAX),
    senderDeviceId: sender.deviceId,
    senderName: sender.deviceName,
    sent: now,
  };
  return { id: command.id, payload: encryptCommand(key, targetDevice, command) };
}

/** Sends a tab; resolves with the command's ID, which receipts refer to. */
export async function sendTab(
  api: CommandApi,
  key: AccountKey,
  sender: { deviceId: string; deviceName: string },
  targetDevice: string,
  tab: { url: string; title: string },
  now = Date.now(),
): Promise<string> {
  const { id, payload } = buildTabCommand(key, sender, targetDevice, tab, now);
  await api.sendCommand(targetDevice, payload);
  return id;
}

/** Seals a receipt for command `ref`, to the device that sent it. */
export function buildReceipt(
  key: AccountKey,
  sender: { deviceId: string; deviceName: string },
  targetDevice: string,
  ref: string,
  status: ReceiptStatus,
  now = Date.now(),
): Uint8Array {
  const receipt: ReceiptCommand = {
    kind: 'receipt',
    id: crypto.randomUUID(),
    ref,
    status,
    senderDeviceId: sender.deviceId,
    senderName: sender.deviceName,
    sent: now,
  };
  return encryptCommand(key, targetDevice, receipt);
}

type Raw = Record<string, unknown>;

/** A non-empty string of at most `max` characters. */
const text = (v: unknown, max: number): v is string => typeof v === 'string' && v.length > 0 && v.length <= max;

/** The fields every command carries: the sender (defaulted when missing) and a send time within the accepted window. */
function envelope(
  data: unknown,
  now: number,
): { d: Raw; sender: Pick<DeviceCommand, 'senderDeviceId' | 'senderName' | 'sent'> } | null {
  if (typeof data !== 'object' || data === null) return null;
  const d = data as Raw;
  if (typeof d.sent !== 'number' || d.sent < now - MAX_AGE_MS || d.sent > now + MAX_FUTURE_MS) return null;
  return {
    d,
    sender: {
      senderDeviceId: typeof d.senderDeviceId === 'string' ? d.senderDeviceId : '',
      senderName: typeof d.senderName === 'string' ? d.senderName.slice(0, 64) : 'another device',
      sent: d.sent,
    },
  };
}

/** Validates a decrypted open-tab command, keeping only the fields we use. */
export function parseOpenTab(data: unknown, now: number): OpenTabCommand | null {
  const e = envelope(data, now);
  if (!e) return null;
  const { d, sender } = e;
  if (d.kind !== 'openTab' || !text(d.id, 64)) return null;
  if (typeof d.url !== 'string' || !isSyncableUrl(d.url)) return null;
  return {
    kind: 'openTab',
    id: d.id,
    url: d.url,
    title: typeof d.title === 'string' ? d.title.slice(0, TAB_TITLE_MAX) : d.url.slice(0, TAB_TITLE_MAX),
    ...sender,
  };
}

/** Validates a decrypted file command, keeping only the fields we use. */
export function parseFile(data: unknown, now: number): FileCommand | null {
  const e = envelope(data, now);
  if (!e) return null;
  const { d, sender } = e;
  if (d.kind !== 'file' || !text(d.id, 64) || !text(d.blobId, 64) || !text(d.name, MAX_FILE_NAME)) return null;
  if (!Number.isSafeInteger(d.size) || (d.size as number) < 0 || (d.size as number) > MAX_FILE_BYTES) return null;
  // 32 bytes in base64.
  if (typeof d.key !== 'string' || d.key.length !== 44) return null;
  return {
    kind: 'file',
    id: d.id,
    blobId: d.blobId,
    name: d.name,
    size: d.size as number,
    mime: typeof d.mime === 'string' ? d.mime.slice(0, 100) : '',
    key: d.key,
    ...sender,
  };
}

/** Validates a decrypted receipt, keeping only the fields we use. */
export function parseReceipt(data: unknown, now: number): ReceiptCommand | null {
  const e = envelope(data, now);
  if (!e) return null;
  const { d, sender } = e;
  if (d.kind !== 'receipt' || !text(d.id, 64) || !text(d.ref, 64)) return null;
  if (typeof d.status !== 'string' || !RECEIPT_STATUSES.includes(d.status)) return null;
  return { kind: 'receipt', id: d.id, ref: d.ref, status: d.status as ReceiptStatus, ...sender };
}

function parseCommand(data: unknown, now: number): DeviceCommand | null {
  return parseOpenTab(data, now) ?? parseFile(data, now) ?? parseReceipt(data, now);
}

interface Item<T> {
  getValue(): Promise<T>;
  setValue(value: T): Promise<void>;
}

export interface ProcessResult {
  opened: number;
  /** Files handed on to be saved. */
  files: number;
  receipts: number;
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
      /**
       * A file command seen before, dropped as a replay. Its blob may be one the sender uploaded again
       * after the first command's answer was lost: nobody will download it, so delete it. Best effort.
       */
      dropReplayedFile?(command: FileCommand): Promise<void>;
      /** Tells the sender of an opened tab. Failing doesn't stop the run: the tab is open. */
      sendReceipt(command: OpenTabCommand, status: 'opened'): Promise<void>;
      /** Another device says what became of a command this one sent. */
      onReceipt(receipt: ReceiptCommand): Promise<void>;
      now?(): number;
    },
  ) {}

  /** Handles every waiting command. Concurrent calls share one run. */
  process(): Promise<ProcessResult> {
    this.running ??= this.run().finally(() => (this.running = undefined));
    return this.running;
  }

  /** What each kind of command does, and which count it adds to. A command is remembered as seen before its handler runs (at most once). */
  private handlers(payload: Uint8Array): {
    [K in DeviceCommand['kind']]: (
      command: Extract<DeviceCommand, { kind: K }>,
      result: ProcessResult,
    ) => Promise<void>;
  } {
    return {
      openTab: async (command, result) => {
        await this.deps.openTab(command);
        result.opened += 1;
        await this.deps
          .sendReceipt(command, 'opened')
          .catch((err: unknown) => console.warn('[ubs] could not send a receipt', err));
      },
      receipt: async (command, result) => {
        await this.deps.onReceipt(command);
        result.receipts += 1;
      },
      file: async (command, result) => {
        await this.deps.receiveFile(command, payload);
        result.files += 1;
      },
    };
  }

  private async run(): Promise<ProcessResult> {
    const result: ProcessResult = { opened: 0, files: 0, receipts: 0, rejected: 0 };
    const pending = await this.deps.api.commands();
    if (pending.length === 0) return result;
    const now = this.deps.now ? this.deps.now() : Date.now();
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
          // The table is keyed by kind, so each handler gets its own kind of command.
          const handle = this.handlers(c.payload)[command.kind] as (
            command: DeviceCommand,
            result: ProcessResult,
          ) => Promise<void>;
          await handle(command, result);
        } else {
          if (command?.kind === 'file') await this.deps.dropReplayedFile?.(command).catch(() => {});
          result.rejected += 1;
        }
        // Acknowledge everything handled, including rejects, so nothing loops forever.
        await this.deps.api.ackCommand(c.id).catch((err: unknown) => {
          // Gone already: acknowledged by a run that read the same list.
          if (!(err instanceof ApiError && err.status === 404)) throw err;
        });
      }
    } finally {
      keys.free();
    }
    return result;
  }
}
