// Handing files from a page to the background over a port (the typed request/response protocol is in `messages.ts`).
import { browser } from 'wxt/browser';

/**
 * A page sending files hands them to the background over a port, since a `File` can't travel in
 * a message and the page may close at any moment. It announces them, so the history lists them at
 * once; copies them into the outbox (`addToOutbox`) under the announced IDs; then closes the port.
 * However the port closes, the background then sends the files that reached the outbox and marks
 * the others failed, so no send is lost without a word.
 */
const HANDOVER_PORT = 'file-handover';

export interface AnnouncedFiles {
  deviceId: string;
  files: { id: string; name: string; size: number; type: string }[];
}

type HandoverReply = { ok: true } | { ok: false; error: string };

/** The page's side: announces `files` to `deviceId`, runs `copy`, and closes the port. */
export async function handOverFiles(announced: AnnouncedFiles, copy: () => Promise<unknown>): Promise<void> {
  const port = browser.runtime.connect({ name: HANDOVER_PORT });
  try {
    const reply = await new Promise<HandoverReply>((resolve, reject) => {
      port.onMessage.addListener((message) => resolve(message as HandoverReply));
      port.onDisconnect.addListener(() => reject(new Error('background did not respond')));
      port.postMessage(announced);
    });
    if (!reply.ok) throw new Error(reply.error);
    await copy();
  } finally {
    port.disconnect();
  }
}

/** The background's side: `announce` checks and lists the files; `handOver` runs once the port closes. */
export function listenForHandovers(handler: {
  announce(announced: AnnouncedFiles): Promise<void>;
  handOver(ids: string[]): Promise<void>;
}): void {
  browser.runtime.onConnect.addListener((port) => {
    if (port.name !== HANDOVER_PORT || port.sender?.id !== browser.runtime.id) return;
    // The IDs announced, once they are listed; the port may close before that.
    let announced: Promise<string[]> = Promise.resolve([]);
    const reply = (message: HandoverReply) => {
      try {
        port.postMessage(message);
      } catch {
        // The page closed meanwhile.
      }
    };
    port.onMessage.addListener((message) => {
      const req = message as AnnouncedFiles;
      announced = handler.announce(req).then(
        () => {
          reply({ ok: true });
          return req.files.map((f) => f.id);
        },
        (err: unknown) => {
          reply({ ok: false, error: err instanceof Error ? err.message : String(err) });
          return [];
        },
      );
    });
    port.onDisconnect.addListener(() => {
      void announced
        .then((ids) => handler.handOver(ids))
        .catch((err: unknown) => console.warn('[ubs] handing files over failed', err));
    });
  });
}
