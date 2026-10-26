// The Shared tab: send files to a device that accepts them (see `sync/files.ts`), and
// what this device sent and received, tabs and files, with where each has got to. Receipts from
// the other device move sent items on (see `sync/share-history.ts`).
//
// The page only puts chosen files in the outbox; the background uploads them, so closing the page
// doesn't stop a send. Received files waiting to be saved (Android) are saved from here.
import { useEffect, useRef, useState } from 'preact/hooks';
import { browser } from 'wxt/browser';

import { addToOutbox, inboxFile } from '@/lib/file-store';
import { handOverFiles, send } from '@/lib/messages';
import { type ShareEntry, type ShareStatus, accountLimitsItem, devicesItem, shareHistoryItem } from '@/lib/page-state';
import { useAsync, useBusy, useStorageItem } from '@/ui/hooks';
import { PageLink } from '@/ui/page-link';
import { fileLimit, formatSize } from '@/ui/size';
import { timeAgo, useNow } from '@/ui/time';

export function Shared() {
  const history = useStorageItem(shareHistoryItem) ?? [];
  const maxFileBytes = useStorageItem(accountLimitsItem)?.maxFileBytes ?? 0;
  const receivers = (useStorageItem(devicesItem) ?? []).filter((d) => !d.current && d.receivesFiles);
  const sent = history.filter((e) => e.direction === 'sent');
  const received = history.filter((e) => e.direction === 'received');
  const { error, run } = useBusy();
  return (
    <div class="stack">
      {maxFileBytes > 0 && receivers.length > 0 && <SendFiles />}
      <HistoryList title="Sent" entries={sent} empty="Tabs and files you send show up here." />
      <HistoryList title="Received" entries={received} empty="Tabs and files sent to this device show up here." />
      {history.length > 0 && (
        <div>
          <button class="link" onClick={() => void run(() => send('clearShareHistory', {}).then(() => {}))}>
            Clear this list
          </button>
        </div>
      )}
      <div class="error" role="alert">
        {error}
      </div>
    </div>
  );
}

// ---------------------------------------------------------------- sending files

function SendFiles() {
  const devices = (useStorageItem(devicesItem) ?? []).filter((d) => !d.current && d.receivesFiles);
  const maxFileBytes = useStorageItem(accountLimitsItem)?.maxFileBytes ?? 0;
  const usage = useAsync(() => send('getUsage', {}));
  const [chosenDevice, setChosenDevice] = useState<string>();
  const [files, setFiles] = useState<File[]>([]);
  const [dragging, setDragging] = useState(false);
  const { busy, error, run } = useBusy();
  const input = useRef<HTMLInputElement>(null);

  // Picking or dropping more adds to the list; the same file twice is listed once.
  const addFiles = (added: FileList | null | undefined) => {
    if (!added?.length) return;
    const key = (f: File) => `${f.name}\0${f.size}\0${f.lastModified}`;
    setFiles((current) => {
      const seen = new Set(current.map(key));
      return [...current, ...[...added].filter((f) => !seen.has(key(f)) && seen.add(key(f)))];
    });
  };

  // With one device there's nothing to choose.
  const target = devices.length === 1 ? devices[0]!.id : devices.find((d) => d.id === chosenDevice)?.id;
  const sendable = files.filter((f) => f.size <= maxFileBytes);
  const total = sendable.reduce((n, f) => n + f.size, 0);
  const left = usage.value ? usage.value.quotaBytes - usage.value.usedBytes : Infinity;
  const noRoom = total > left;
  const limit = fileLimit(maxFileBytes, usage.value);

  const sendAll = () =>
    run(async () => {
      if (!target) throw new Error('Choose a device to send to');
      const ids = sendable.map(() => crypto.randomUUID());
      const files = sendable.map((f, i) => ({ id: ids[i]!, name: f.name, size: f.size, type: f.type }));
      await handOverFiles({ deviceId: target, files }, () => addToOutbox(sendable, ids));
      setFiles([]);
      usage.reload();
    });

  return (
    <div class="stack">
      <div>
        <h3>Send files to</h3>
        <div class="send">
          {devices.map((d) => (
            <button
              key={d.id}
              class={d.id === target ? 'primary' : undefined}
              aria-pressed={d.id === target}
              onClick={() => setChosenDevice(d.id)}
            >
              {d.name}
            </button>
          ))}
        </div>
      </div>
      <input
        ref={input}
        type="file"
        multiple
        hidden
        onChange={(e) => {
          addFiles(e.currentTarget.files);
          e.currentTarget.value = '';
        }}
      />
      <button
        type="button"
        class={dragging ? 'drop-zone dragging' : 'drop-zone'}
        onClick={() => input.current?.click()}
        onDragOver={(e) => {
          if (!e.dataTransfer?.types.includes('Files')) return;
          e.preventDefault();
          e.dataTransfer.dropEffect = 'copy';
          setDragging(true);
        }}
        onDragLeave={(e) => {
          if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setDragging(false);
        }}
        onDrop={(e) => {
          e.preventDefault();
          setDragging(false);
          addFiles(e.dataTransfer?.files);
        }}
      >
        <span>Drop files here, or choose files…</span>
        <span class="muted">
          {limit.byStorage
            ? `Up to ${formatSize(limit.bytes)}, the storage left on the server`
            : `Up to ${formatSize(limit.bytes)} each`}
        </span>
      </button>
      {files.length > 0 && (
        <ul class="file-list">
          {files.map((f, i) => (
            <li key={`${f.name}-${f.size}-${f.lastModified}`}>
              <span class="page-title">{f.name}</span>
              <span class={f.size > maxFileBytes ? 'error' : 'muted'}>
                {f.size > maxFileBytes ? `Too large (max ${formatSize(maxFileBytes)})` : formatSize(f.size)}
              </span>
              <button
                type="button"
                class="icon-button"
                aria-label={`Remove ${f.name}`}
                title="Remove"
                onClick={() => setFiles((current) => current.filter((_, j) => j !== i))}
              >
                ×
              </button>
            </li>
          ))}
        </ul>
      )}
      {files.length > 0 && (
        <button
          class="primary"
          disabled={busy || !target || sendable.length === 0 || noRoom}
          onClick={() => void sendAll()}
        >
          {noRoom
            ? `Not enough storage left on the server (${formatSize(Math.max(0, left))})`
            : `Send ${sendable.length} ${sendable.length === 1 ? 'file' : 'files'}`}
        </button>
      )}
      <div class="error" role="alert">
        {error}
      </div>
    </div>
  );
}

// ---------------------------------------------------------------- history

function HistoryList(props: { title: string; entries: ShareEntry[]; empty: string }) {
  const now = useNow();
  return (
    <div>
      <h3>{props.title}</h3>
      {props.entries.length === 0 ? (
        <p class="muted">{props.empty}</p>
      ) : (
        <ul class="share-list">
          {props.entries.map((e) => (
            <Row key={e.id} entry={e} now={now} />
          ))}
        </ul>
      )}
    </div>
  );
}

/**
 * Two lines: the title, cut short with an ellipsis, and when; then what it is and where it got
 * to, with any actions after it, wrapping as a whole on narrow screens.
 */
function Row({ entry: e, now }: { entry: ShareEntry; now: number }) {
  const { error, run } = useBusy();
  const failed = e.status === 'failed' || e.status === 'refused' || e.status === 'unsaved';
  const kind = e.kind === 'tab' ? 'Tab' : e.size !== undefined ? `File, ${formatSize(e.size)}` : 'File';
  return (
    <li>
      <div class="share-head">
        {e.kind === 'tab' && e.url ? (
          <PageLink url={e.url} title={e.title} />
        ) : (
          <span class="page-title" title={e.title}>
            {e.title}
          </span>
        )}
        <span class="muted share-time">{timeAgo(e.changed, now)}</span>
      </div>
      <div class="share-status">
        <span class={failed ? 'error' : 'muted'}>{`${kind} · ${statusText(e)}`}</span>
        {e.direction === 'sent' && e.kind === 'file' && e.status === 'failed' && !e.noFile && (
          <button
            class="link"
            onClick={() => void run(() => send('sendFiles', { deviceId: e.deviceId, fileIds: [e.id] }).then(() => {}))}
          >
            Retry
          </button>
        )}
        {e.direction === 'sent' && e.kind === 'file' && CANCELLABLE.includes(e.status) && !e.noFile && (
          <button class="link" onClick={() => void run(() => send('cancelFileSend', { id: e.id }).then(() => {}))}>
            Cancel
          </button>
        )}
        {e.direction === 'received' && e.chunks !== undefined && <SaveFile entry={e} />}
        {e.direction === 'received' && e.chunks !== undefined && e.status === 'received' && (
          <button class="link" onClick={() => void run(() => send('discardReceivedFile', { id: e.id }).then(() => {}))}>
            Discard
          </button>
        )}
        {e.downloadId !== undefined && browser.downloads?.show && (
          <button class="link" onClick={() => browser.downloads.show(e.downloadId!)}>
            Show
          </button>
        )}
      </div>
      {error && (
        <div class="error" role="alert">
          {error}
        </div>
      )}
    </li>
  );
}

/**
 * A plain download link to a received file built from its chunks in the inbox, so Firefox for
 * Android saves it like any page's download. The object URL lives as long as the row.
 */
function SaveFile({ entry }: { entry: ShareEntry }) {
  const [url, setUrl] = useState<string | null>();
  useEffect(() => {
    let made: string | undefined;
    let live = true;
    void inboxFile(entry.id, entry.chunks!, entry.mime ?? '').then(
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
  }, [entry.id]);
  if (url === null) return <span class="error">Part of this file is missing. Ask for it to be sent again.</span>;
  if (!url) return null;
  return (
    <a
      class={entry.status === 'saved' ? 'button' : 'button primary'}
      href={url}
      download={entry.title}
      onClick={() => void send('fileSaved', { id: entry.id })}
    >
      {entry.status === 'saved' ? 'Save again' : 'Save'}
    </a>
  );
}

/** Sent files the other device hasn't got yet: cancelling deletes them from the server. */
const CANCELLABLE: ShareStatus[] = ['queued', 'waiting', 'sending', 'failed', 'sent'];

function statusText(e: ShareEntry): string {
  const name = e.deviceName;
  if (e.direction === 'received') {
    switch (e.status) {
      case 'opened':
        return `from ${name}, opened`;
      case 'received':
        return `from ${name}, waiting to be saved`;
      case 'saved':
        return `from ${name}, saved to Downloads`;
      case 'refused':
        return `from ${name}, refused: receiving files was off`;
      default:
        return `from ${name}, couldn’t be saved`;
    }
  }
  switch (e.status) {
    case 'queued':
      // A file whose send stopped part-way carries on by itself; `error` says why it stopped.
      return e.kind === 'file' && e.error
        ? `${e.error}; will carry on sending to ${name}`
        : `offline, will send to ${name}`;
    case 'waiting':
      return `waiting to send to ${name}`;
    case 'sending':
      return `sending to ${name}, ${e.size ? Math.floor(((e.sentBytes ?? 0) / e.size) * 100) : 0}%`;
    case 'failed':
      return e.error ? `not sent (${e.error})` : 'not sent';
    case 'cancelled':
      return `cancelled before ${name} got it`;
    case 'sent':
      return `sent to ${name}`;
    case 'opened':
      return `opened on ${name}`;
    case 'received':
      return `received by ${name}, not saved yet`;
    case 'saved':
      return `saved on ${name}`;
    case 'refused':
      return `refused: ${name} isn’t accepting files`;
    case 'unsaved':
      return `${name} couldn’t save it`;
  }
}
