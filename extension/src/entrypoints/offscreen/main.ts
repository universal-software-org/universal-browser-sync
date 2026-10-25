// Chrome's offscreen document: makes object URLs of received files for the service worker,
// which can't (see `background/downloads.ts`).
import { browser } from 'wxt/browser';

import { inboxFile } from '@/lib/file-store';
import { type OffscreenRequest, isOffscreenRequest } from '@/lib/offscreen';

async function handle(req: OffscreenRequest): Promise<string | null> {
  if (req.type === 'ubsOffscreenRevoke') {
    URL.revokeObjectURL(req.url);
    return null;
  }
  const file = await inboxFile(req.fileId, req.chunks, req.mime);
  if (!file) throw new Error('Part of the file is missing');
  return URL.createObjectURL(file);
}

browser.runtime.onMessage.addListener((message: unknown, sender) => {
  // Only the extension's own background; every other message is the background's to answer.
  if (sender.id !== browser.runtime.id || !isOffscreenRequest(message)) return undefined;
  return handle(message).then(
    (value) => ({ ok: true, value }),
    (err: unknown) => ({ ok: false, error: err instanceof Error ? err.message : String(err) }),
  );
});
