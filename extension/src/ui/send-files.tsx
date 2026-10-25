// The Files tab: pick files and send them to a device that accepts them (see `sync/files.ts`).
// The page only puts the files in the outbox; the background uploads them, so closing the page
// doesn't stop a send, and reopening it shows how the sends went.
import { useRef, useState } from 'preact/hooks';
import { browser } from 'wxt/browser';

import { addToOutbox } from '@/lib/file-store';
import { send } from '@/lib/messages';
import { type FileTransfer, accountLimitsItem, devicesItem, fileTransfersItem } from '@/lib/page-state';
import { useAsync, useBusy, useStorageItem } from '@/ui/hooks';
import { formatSize } from '@/ui/size';

/**
 * Firefox closes the popup when its file picker opens, losing the choice (bug 1292701), so its
 * popup sends the user to the settings page's Files tab to pick.
 */
const pickerClosesPage = import.meta.env.BROWSER === 'firefox' && location.pathname.endsWith('/popup.html');

export function SendFiles() {
  const devices = (useStorageItem(devicesItem) ?? []).filter((d) => !d.current && d.receivesFiles);
  const maxFileBytes = useStorageItem(accountLimitsItem)?.maxFileBytes ?? 0;
  const transfers = useStorageItem(fileTransfersItem) ?? [];
  const usage = useAsync(() => send('getUsage', {}));
  const [chosenDevice, setChosenDevice] = useState<string>();
  const [files, setFiles] = useState<File[]>([]);
  const { busy, error, run } = useBusy();
  const input = useRef<HTMLInputElement>(null);

  // With one device there's nothing to choose.
  const target = devices.length === 1 ? devices[0]!.id : devices.find((d) => d.id === chosenDevice)?.id;
  const sendable = files.filter((f) => f.size <= maxFileBytes);
  const total = sendable.reduce((n, f) => n + f.size, 0);
  const left = usage.value ? usage.value.quotaBytes - usage.value.usedBytes : Infinity;
  const noRoom = total > left;

  const choose = () => {
    if (!pickerClosesPage) return input.current?.click();
    void browser.tabs.create({ url: browser.runtime.getURL('/options.html#files') }).then(() => window.close());
  };
  const sendAll = () =>
    run(async () => {
      if (!target) throw new Error('Choose a device to send to');
      const fileIds = await addToOutbox(sendable);
      await send('sendFiles', { deviceId: target, fileIds });
      setFiles([]);
      usage.reload();
    });

  return (
    <div class="stack">
      <div>
        <h3>Send to</h3>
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
          setFiles([...(e.currentTarget.files ?? [])]);
          e.currentTarget.value = '';
        }}
      />
      <div class="row">
        <button onClick={choose}>Choose files…</button>
        <span class="muted">{`Up to ${formatSize(maxFileBytes)} each`}</span>
      </div>
      {files.length > 0 && (
        <ul class="file-list">
          {files.map((f, i) => (
            <li key={i}>
              <span class="page-title">{f.name}</span>
              <span class={f.size > maxFileBytes ? 'error' : 'muted'}>
                {f.size > maxFileBytes ? `Too large (max ${formatSize(maxFileBytes)})` : formatSize(f.size)}
              </span>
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
      <Transfers transfers={transfers} />
    </div>
  );
}

function Transfers({ transfers }: { transfers: FileTransfer[] }) {
  const { error, run } = useBusy();
  if (transfers.length === 0) return null;
  const finished = transfers.some((t) => t.state === 'sent' || t.state === 'failed');
  return (
    <div>
      <h3>Sent from this browser</h3>
      <ul class="file-list">
        {transfers.map((t) => (
          <li key={t.id}>
            <span class="page-title" title={t.name}>
              {t.name}
            </span>
            <span class={t.state === 'failed' ? 'error' : 'muted'}>{transferText(t)}</span>
            {t.state === 'failed' && (
              <button
                class="link"
                onClick={() =>
                  void run(() => send('sendFiles', { deviceId: t.deviceId, fileIds: [t.id] }).then(() => {}))
                }
              >
                Retry
              </button>
            )}
          </li>
        ))}
      </ul>
      {finished && (
        <button class="link" onClick={() => void run(() => send('clearFileTransfers', {}).then(() => {}))}>
          Clear finished
        </button>
      )}
      <div class="error" role="alert">
        {error}
      </div>
    </div>
  );
}

function transferText(t: FileTransfer): string {
  switch (t.state) {
    case 'waiting':
      return `Waiting to send to ${t.deviceName}`;
    case 'sending':
      return `Sending ${t.size > 0 ? Math.floor((t.sentBytes / t.size) * 100) : 0}%`;
    case 'sent':
      return `Sent to ${t.deviceName}`;
    case 'failed':
      return t.error ?? 'Failed';
  }
}
