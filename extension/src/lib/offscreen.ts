// Messages between Chrome's service worker and its offscreen document (see `background/downloads.ts`).

/** The offscreen document's page, as `runtime.getURL` takes it. */
export const OFFSCREEN_PATH = '/offscreen.html';

export type OffscreenRequest =
  /** Answers an object URL of the received file whose chunks are in the inbox. */
  | { type: 'ubsOffscreenFileUrl'; fileId: string; chunks: number; mime: string }
  | { type: 'ubsOffscreenRevoke'; url: string };

export function isOffscreenRequest(message: unknown): message is OffscreenRequest {
  const type = (message as { type?: unknown } | null)?.type;
  return type === 'ubsOffscreenFileUrl' || type === 'ubsOffscreenRevoke';
}
