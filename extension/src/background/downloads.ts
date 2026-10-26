// Saves a received file to the Downloads folder.
//
// On Android the extension doesn't save it: Firefox for Android's downloads API is missing or
// doesn't save what the background hands it, so the file stays in the inbox and a page
// (`entrypoints/received`) offers it with a Save link, which Firefox downloads like any page's.
//
// `downloads.download` needs a URL. Firefox's background page can make an object URL of the
// file itself. Chrome's service worker has no `URL.createObjectURL`, so an offscreen document
// (`entrypoints/offscreen`) makes it: it reads the file's chunks from the inbox in IndexedDB
// itself, since Chrome's runtime messages can't carry a Blob. Either way the file is never
// read into memory whole: it is a Blob of the on-disk chunk Blobs.
import { browser } from 'wxt/browser';

import { inboxFile } from '@/lib/file-store';
import { type OffscreenRequest, OFFSCREEN_PATH } from '@/lib/offscreen';
import { receivedFilesItem } from '@/lib/page-state';
import { isAndroid } from '@/lib/platform';
import type { FileCommand } from '@/sync/commands';
import { sanitizeFilename } from '@/sync/files';

export const RECEIVED_PAGE_PATH = '/received.html' as const;

/** Whether this browser can save files from the extension now (the permission is optional). */
export function canDownload(): boolean {
  return browser.downloads !== undefined;
}

/** Whether this device can take files now: saved by the extension, or by the user from a page on Android. */
export async function canReceiveFiles(): Promise<boolean> {
  return canDownload() || (await isAndroid());
}

/** Lists the file whose chunks are in the inbox under `command.id` on the received page, and shows the page. */
export async function offerReceivedFile(command: FileCommand, chunks: number): Promise<void> {
  const list = await receivedFilesItem.getValue();
  if (!list.some((f) => f.id === command.id)) {
    await receivedFilesItem.setValue([
      ...list,
      {
        id: command.id,
        name: sanitizeFilename(command.name),
        mime: command.mime,
        size: command.size,
        chunks,
        senderName: command.senderName,
        at: Date.now(),
      },
    ]);
  }
  const url = browser.runtime.getURL(RECEIVED_PAGE_PATH);
  const [open] = await browser.tabs.query({ url });
  if (open?.id !== undefined) await browser.tabs.update(open.id, { active: true });
  else await browser.tabs.create({ url, active: true });
}

/** Saves the file whose chunks are in the inbox under `command.id`; resolves with the download's ID once it is on disk. */
export async function saveReceivedFile(command: FileCommand, chunks: number): Promise<number> {
  if (!canDownload()) throw new Error('Saving files is not allowed in this browser');
  const viaOffscreen = typeof URL.createObjectURL !== 'function';
  let url: string;
  if (viaOffscreen) {
    await ensureOffscreen();
    url = await askOffscreen<string>({ type: 'ubsOffscreenFileUrl', fileId: command.id, chunks, mime: command.mime });
  } else {
    const file = await inboxFile(command.id, chunks, command.mime);
    if (!file) throw new Error('Part of the file is missing');
    url = URL.createObjectURL(file);
  }
  try {
    const id = await browser.downloads.download({
      url,
      filename: sanitizeFilename(command.name),
      conflictAction: 'uniquify',
      saveAs: false,
    });
    await finished(id);
    return id;
  } finally {
    if (viaOffscreen) await askOffscreen({ type: 'ubsOffscreenRevoke', url }).catch(() => undefined);
    else URL.revokeObjectURL(url);
  }
}

/** Resolves when download `id` completes; rejects if it is interrupted. */
function finished(id: number): Promise<void> {
  return new Promise((resolve, reject) => {
    const settle = (state: string | undefined, error?: string) => {
      if (state !== 'complete' && state !== 'interrupted') return false;
      browser.downloads.onChanged.removeListener(onChanged);
      if (state === 'complete') resolve();
      else reject(new Error(`The download was interrupted${error ? ` (${error})` : ''}`));
      return true;
    };
    const onChanged = (delta: Browser.downloads.DownloadDelta) => {
      if (delta.id === id) settle(delta.state?.current, delta.error?.current);
    };
    browser.downloads.onChanged.addListener(onChanged);
    // It may have finished before the listener was added.
    void browser.downloads.search({ id }).then(([item]) => settle(item?.state, item?.error));
  });
}

async function ensureOffscreen(): Promise<void> {
  const url = browser.runtime.getURL(OFFSCREEN_PATH);
  const existing = await browser.runtime.getContexts({ contextTypes: ['OFFSCREEN_DOCUMENT'], documentUrls: [url] });
  if (existing.length > 0) return;
  await browser.offscreen.createDocument({
    url,
    reasons: ['BLOBS'],
    justification: 'Saves files sent from your other devices to the Downloads folder.',
  });
}

async function askOffscreen<T>(req: OffscreenRequest): Promise<T> {
  const reply = (await browser.runtime.sendMessage(req)) as { ok: true; value: T } | { ok: false; error: string };
  if (!reply) throw new Error('The offscreen document did not answer');
  if (!reply.ok) throw new Error(reply.error);
  return reply.value;
}
