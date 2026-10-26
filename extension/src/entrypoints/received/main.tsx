// Files sent to this device, for the user to save, where the extension can't save them itself
// (Firefox for Android; see `background/downloads.ts`). The Save link is a plain download link
// to the file built from its chunks in the inbox, so Firefox saves it like any page's download.
//
// A saved file is forgotten the next time this page opens, not at once: Firefox may still be
// reading it, or ask first and be refused. The object URLs live as long as the page.
import '@/lib/ui.css';
import { render } from 'preact';
import { useEffect, useState } from 'preact/hooks';

import { inboxFile, removeInboxFile } from '@/lib/file-store';
import { type ReceivedFile, receivedFilesItem } from '@/lib/page-state';
import { useStorageItem } from '@/ui/hooks';
import { formatSize } from '@/ui/size';
import { timeAgo, useNow } from '@/ui/time';

async function edit(change: (list: ReceivedFile[]) => ReceivedFile[]): Promise<void> {
  await receivedFilesItem.setValue(change(await receivedFilesItem.getValue()));
}

async function forget(ids: string[]): Promise<void> {
  await Promise.all(ids.map((id) => removeInboxFile(id)));
  await edit((list) => list.filter((f) => !ids.includes(f.id)));
}

function App() {
  const [ready, setReady] = useState(false);
  const files = useStorageItem(receivedFilesItem);
  useEffect(() => {
    void receivedFilesItem
      .getValue()
      .then((list) => forget(list.filter((f) => f.saved).map((f) => f.id)))
      .finally(() => setReady(true));
  }, []);
  const now = useNow();
  if (!ready || !files) return null;
  return (
    <div class="stack">
      <h1>Received files</h1>
      {files.length === 0 && <p class="muted">Nothing waiting. Files sent to this device show up here.</p>}
      {files.map((f) => (
        <Entry key={f.id} file={f} now={now} />
      ))}
    </div>
  );
}

function Entry({ file, now }: { file: ReceivedFile; now: number }) {
  const [url, setUrl] = useState<string | null>();
  useEffect(() => {
    let made: string | undefined;
    let live = true;
    void inboxFile(file.id, file.chunks, file.mime).then(
      (blob) => {
        made = blob ? URL.createObjectURL(blob) : undefined;
        if (live) setUrl(made ?? null);
      },
      () => live && setUrl(null),
    );
    return () => {
      live = false;
      if (made) URL.revokeObjectURL(made);
    };
  }, [file.id]);

  return (
    <fieldset class="stack">
      <div>
        <strong>{file.name}</strong>
        <div class="muted">
          {formatSize(file.size)} from {file.senderName}, {timeAgo(file.at, now)}
        </div>
      </div>
      {url === null && <div class="error">Part of this file is missing. Ask for it to be sent again.</div>}
      <div class="row">
        {file.saved ? (
          <span class="muted">Saved. Check your downloads.</span>
        ) : (
          url && (
            <a
              class="button primary"
              href={url}
              download={file.name}
              onClick={() => void edit((list) => list.map((f) => (f.id === file.id ? { ...f, saved: true } : f)))}
            >
              Save
            </a>
          )
        )}
        <button type="button" onClick={() => void forget([file.id])}>
          {file.saved ? 'Remove' : 'Discard'}
        </button>
      </div>
    </fieldset>
  );
}

render(<App />, document.querySelector<HTMLElement>('#app')!);
