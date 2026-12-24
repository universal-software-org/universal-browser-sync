// Mobile browsers (Firefox for Android, Vivaldi) lack several desktop extension APIs.
import { afterEach, describe, expect, it, vi } from 'vitest';
import { fakeBrowser } from 'wxt/testing/fake-browser';

import { Controller } from '@/background/controller';
import { canDownload } from '@/background/downloads';
import { wipeLocalData } from '@/background/wipe';
import { inboxFile } from '@/lib/file-store';
import { availableCollections } from '@/lib/optional-permissions';
import { accountItem, shareHistoryItem } from '@/lib/page-state';
import { CommandProcessor, type ReceiptCommand, sendTab } from '@/sync/commands';
import { sendFile } from '@/sync/files';

import { PASSPHRASE, type TestDevice, addDevice, memoryItem, serverUrl, uniqueLogin } from './helpers';

const DESKTOP_ONLY = ['contextMenus', 'idle', 'windows', 'notifications', 'bookmarks', 'history'] as const;
const fake = fakeBrowser as unknown as Record<string, unknown>;
const saved = Object.fromEntries(DESKTOP_ONLY.map((name) => [name, fake[name]]));
/** Tab events that not every mobile browser has (nor the fake browser). */
const MAYBE_MISSING_TAB_EVENTS = ['onMoved', 'onAttached'] as const;
const tabs = fakeBrowser.tabs as unknown as Record<string, unknown>;
const savedTabEvents = Object.fromEntries(MAYBE_MISSING_TAB_EVENTS.map((name) => [name, tabs[name]]));

const savedDownloads = fake.downloads;

/** The permissions the browser knows; `permissions.contains` rejects any other, as Firefox does. */
function knownPermissions(names: readonly string[]): void {
  vi.spyOn(fakeBrowser.permissions, 'contains').mockImplementation(async ({ permissions = [] }) => {
    if (permissions.some((name) => !names.includes(name))) throw new Error('Invalid permission');
    return false;
  });
}

/**
 * Firefox for Android: none of the desktop-only APIs, nor their permissions, and a downloads API
 * that can't save what the background hands it (the fake browser's isn't implemented).
 */
function asMobile(): void {
  for (const name of DESKTOP_ONLY) delete fake[name];
  for (const name of MAYBE_MISSING_TAB_EVENTS) delete tabs[name];
  knownPermissions(['downloads']);
}

/** Vivaldi for Android: Chromium, whose history and bookmarks APIs are absent until granted. */
function asVivaldiAndroid(): void {
  for (const name of ['bookmarks', 'history']) delete fake[name];
  knownPermissions(['bookmarks', 'history', 'downloads']);
}

afterEach(() => {
  Object.assign(fake, saved);
  Object.assign(tabs, savedTabEvents);
  fake.downloads = savedDownloads;
  vi.restoreAllMocks();
});

describe('on a mobile browser', () => {
  it('starts without the desktop-only APIs', async () => {
    asMobile();
    // Present on mobile too, but not implemented by the fake browser.
    for (const event of [fakeBrowser.permissions.onAdded, fakeBrowser.permissions.onRemoved]) {
      vi.spyOn(event, 'addListener').mockImplementation(() => undefined);
    }
    const controller = new Controller('firefox');
    expect(() => controller.start()).not.toThrow();
    // Let the start-up work that runs in the background settle; it must not reject.
    await new Promise((resolve) => setTimeout(resolve, 50));
  });

  it('opens a received tab in front, as there is no notification to point at it', async () => {
    const login = uniqueLogin();
    const controller = new Controller('firefox');
    await controller.account.signup({ serverUrl: serverUrl(), login, passphrase: PASSPHRASE, deviceName: 'Phone' });
    const other = await addDevice({ login });
    const { deviceId } = (await accountItem.getValue())!;
    await sendTab(other.client, other.key, { deviceId: other.deviceId, deviceName: 'Desktop' }, deviceId, {
      url: 'https://example.com/sent',
      title: 'Sent',
    });

    asMobile();
    Object.assign(controller, { askForCommands: true });
    await controller.processCommands();
    const tabs = await fakeBrowser.tabs.query({ url: 'https://example.com/sent' });
    expect(tabs).toEqual([expect.objectContaining({ active: true })]);
  });

  it.each([
    ['when the download fails', () => {}],
    ['without a downloads API', () => delete fake.downloads],
  ])('keeps a received file to save from Shared %s, and tells the sender', async (_, setUp) => {
    const login = uniqueLogin();
    const controller = new Controller('firefox');
    await controller.account.signup({ serverUrl: serverUrl(), login, passphrase: PASSPHRASE, deviceName: 'Phone' });
    const other = await addDevice({ login });
    const { deviceId } = (await accountItem.getValue())!;
    asMobile();
    setUp();
    await controller.handlers().setReceiveFiles({ type: 'setReceiveFiles', enabled: true });
    const data = new TextEncoder().encode('hello phone');
    const commandId = await sendFile(
      other.client,
      other.key,
      { deviceId: other.deviceId, deviceName: 'Desktop' },
      deviceId,
      { blob: new Blob([data]), name: 'notes.txt', type: 'text/plain' },
    );

    Object.assign(controller, { askForCommands: true });
    await controller.processCommands();
    await controller.receiveFiles();
    const [received] = await shareHistoryItem.getValue();
    expect(received).toMatchObject({
      id: commandId,
      direction: 'received',
      title: 'notes.txt',
      size: data.length,
      chunks: 1,
      deviceName: 'Desktop',
      status: 'received',
    });
    const file = await inboxFile(commandId, 1, 'text/plain');
    expect(new Uint8Array(await file!.arrayBuffer())).toEqual(data);
    const page = await fakeBrowser.tabs.query({ url: fakeBrowser.runtime.getURL('/options.html#shared') });
    expect(page).toEqual([expect.objectContaining({ active: true })]);

    // Saved from the page: the sender hears it was received, then saved.
    await controller.handlers().fileSaved({ type: 'fileSaved', id: commandId });
    expect((await shareHistoryItem.getValue())[0]).toMatchObject({ status: 'saved', chunks: 1 });
    expect((await receipts(other)).map((r) => [r.ref, r.status])).toEqual([
      [commandId, 'received'],
      [commandId, 'saved'],
    ]);
  });

  it('has nothing to wipe without bookmarks and history', async () => {
    asMobile();
    await expect(wipeLocalData()).resolves.toBeUndefined();
  });

  it('offers neither history nor bookmarks', async () => {
    asMobile();
    expect(await availableCollections()).toEqual(new Set());
  });
});

describe('availableCollections', () => {
  it('offers both before they are granted, on desktop and Vivaldi for Android', async () => {
    asVivaldiAndroid();
    expect(await availableCollections()).toEqual(new Set(['history', 'bookmarks']));
  });

  it('offers an API the browser has, even if it rejects the permission', async () => {
    asMobile();
    fake.history = saved.history;
    expect(await availableCollections()).toEqual(new Set(['history']));
  });
});

describe('canDownload', () => {
  it('needs the downloads API', () => {
    delete fake.downloads;
    expect(canDownload()).toBe(false);
  });

  it('makes the file URL here, or in an offscreen document', () => {
    expect(canDownload()).toBe(true);
    // As in Chrome's service worker.
    const url = URL as unknown as Record<string, unknown>;
    const createObjectURL = url.createObjectURL;
    const offscreen = fake.offscreen;
    delete url.createObjectURL;
    delete fake.offscreen;
    try {
      expect(canDownload()).toBe(false);
      fake.offscreen = offscreen;
      expect(canDownload()).toBe(true);
    } finally {
      url.createObjectURL = createObjectURL;
      fake.offscreen = offscreen;
    }
  });
});

async function receipts(device: TestDevice): Promise<ReceiptCommand[]> {
  const got: ReceiptCommand[] = [];
  await new CommandProcessor({
    api: device.client,
    key: device.key,
    deviceId: device.deviceId,
    seen: memoryItem<string[]>([]),
    openTab: async () => {},
    receiveFile: async () => {},
    sendReceipt: async () => {},
    onReceipt: async (r) => void got.push(r),
  }).process();
  return got;
}
