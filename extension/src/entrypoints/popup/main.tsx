import '@/lib/ui.css';
import { render } from 'preact';
import { useEffect, useState } from 'preact/hooks';
import { browser, type Browser } from 'wxt/browser';

import { isSyncableUrl } from '@/collections/tabs';
import type { DeviceInfo } from '@/lib/device-meta';
import { type SignedInStatus, type Status, send } from '@/lib/messages';
import { isAndroid } from '@/lib/platform';
import { isInsecureServer } from '@/lib/server-url';
import {
  type ShareEntry,
  accountItem,
  devicesItem,
  type LastSync,
  lastSyncItem,
  shareHistoryItem,
} from '@/lib/page-state';
import { BrandTitle, Form, SignOutNotice } from '@/ui/components';
import { DataViews } from '@/ui/data-views';
import { errorMessage, useAsync, useBusy, useStorageItem } from '@/ui/hooks';
import { pickerClosesPage } from '@/ui/page-link';
import { timeAgo, useNow } from '@/ui/time';

/** The popup reopens on the tab it was left on. */
const VIEW_KEY = 'popupView';
function loadView(): string | null {
  try {
    return localStorage.getItem(VIEW_KEY);
  } catch {
    return null;
  }
}
function saveView(view: string): void {
  try {
    localStorage.setItem(VIEW_KEY, view);
  } catch {
    // Not remembered; the popup opens on Open tabs.
  }
}

const openSettings = () => void browser.runtime.openOptionsPage().then(() => window.close());

const SettingsButton = () => <button onClick={openSettings}>Settings</button>;

/** Everything the first draw needs, asked for at once. */
async function load(): Promise<{ status: Status; active?: Browser.tabs.Tab; devices: DeviceInfo[] }> {
  const [status, [active], devices] = await Promise.all([
    send('getStatus', {}),
    browser.tabs.query({ active: true, currentWindow: true }),
    devicesItem.getValue(),
  ]);
  return { status, active, devices };
}

function Popup() {
  const { value, error, reload } = useAsync(load);
  // Signed out (or in) while open, e.g. removed from another device: show where things stand now.
  useEffect(
    () =>
      accountItem.watch((next, previous) => {
        if (next?.deviceToken !== previous?.deviceToken) reload();
      }),
    [reload],
  );
  if (error) return <p class="error">{error}</p>;
  if (!value) return null;
  const { status } = value;
  if (status.state === 'signedOut') return <SignedOut />;
  if (status.state === 'locked') return <Locked status={status} onUnlocked={reload} />;
  return <Unlocked status={status} active={value.active} devices={value.devices} onLocked={reload} />;
}

function SignedOut() {
  return (
    <>
      <BrandTitle />
      <SignOutNotice />
      <p class="muted">Sync tabs, history and bookmarks, end-to-end encrypted.</p>
      <button class="primary" onClick={openSettings}>
        Sign in or create account
      </button>
    </>
  );
}

function Locked({ status, onUnlocked }: { status: SignedInStatus; onUnlocked: () => void }) {
  const [passphrase, setPassphrase] = useState('');
  const { busy, error, run } = useBusy();
  return (
    <>
      <h1>Sync is locked</h1>
      <p class="muted">{status.login}</p>
      <Form
        busy={busy}
        onSubmit={() =>
          void run(async () => {
            await send('unlock', { passphrase });
            onUnlocked();
          })
        }
      >
        <label>
          Passphrase
          <input
            type="password"
            autocomplete="current-password"
            required
            autofocus
            value={passphrase}
            onInput={(e) => setPassphrase(e.currentTarget.value)}
          />
        </label>
        <button class="primary" type="submit">
          Unlock
        </button>
        <div class="error" role="alert">
          {error}
        </div>
      </Form>
      <div class="row">
        <SettingsButton />
      </div>
    </>
  );
}

function syncText(s: LastSync | null | undefined, now: number): string {
  if (s?.error) return `Sync failed: ${s.error}`;
  if (s?.offline) return `Offline, will retry${s.at ? ` · synced ${timeAgo(s.at, now)}` : ''}`;
  return s?.at ? `Synced ${timeAgo(s.at, now)}` : 'Not synced yet';
}

function Unlocked(props: {
  status: SignedInStatus;
  active?: Browser.tabs.Tab;
  devices: DeviceInfo[];
  onLocked: () => void;
}) {
  // Follows storage, so a sync that finishes while the popup is open shows up by itself.
  const stored = useStorageItem(lastSyncItem, props.status.lastSync);
  // Kept for the few outcomes the background reports without storing them.
  const [clicked, setClicked] = useState<LastSync>();
  const [syncing, setSyncing] = useState(false);
  const now = useNow();
  const lastSync = clicked && (!stored || clicked.at > stored.at) ? clicked : stored;
  const sync = async () => {
    setSyncing(true);
    try {
      setClicked(await send('syncNow', {}));
    } catch (err) {
      setClicked({ at: Date.now(), error: errorMessage(err) });
    } finally {
      setSyncing(false);
    }
  };
  return (
    <>
      <div class="row popup-header">
        <BrandTitle />
        <div class="row">
          <SettingsButton />
          <button onClick={() => void send('lock', {}).then(props.onLocked)}>Lock</button>
        </div>
      </div>
      <div class="sync-line" aria-live="polite">
        <span class={lastSync?.error ? 'error' : 'muted'}>{syncText(lastSync, now)}</span>
        <button
          class={syncing ? 'icon-button spinning' : 'icon-button'}
          title="Sync now"
          aria-label="Sync now"
          disabled={syncing}
          onClick={() => void sync()}
        >
          ↻
        </button>
      </div>
      <div class="error" hidden={!isInsecureServer(props.status.serverUrl)}>
        Not encrypted in transit: this server uses http://.
      </div>
      <SendTab active={props.active} initialDevices={props.devices} />
      <DataViews
        unlocked
        initial={loadView()}
        onSelect={saveView}
        // Sending files needs a file picker, which would close this popup.
        elsewhere={pickerClosesPage() ? { shared: '/options.html#shared' } : undefined}
      />
    </>
  );
}

function SendTab({ active, initialDevices }: { active?: Browser.tabs.Tab; initialDevices: DeviceInfo[] }) {
  const devices = (useStorageItem(devicesItem, initialDevices) ?? []).filter((d) => !d.current);
  const history = useStorageItem(shareHistoryItem) ?? [];
  const [sending, setSending] = useState<Record<string, true>>({});
  const [error, setError] = useState('');
  if (!active?.url || !isSyncableUrl(active.url) || devices.length === 0) return <div />;
  const { url, title = url } = active;
  const sendTo = async (d: DeviceInfo) => {
    setSending((s) => ({ ...s, [d.id]: true }));
    setError('');
    try {
      const { queued } = await send('sendTab', { deviceId: d.id, url, title });
      if (queued) setError('Offline. It will be sent when the connection returns.');
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSending(({ [d.id]: _, ...rest }) => rest);
    }
  };
  // The newest send of this page to each device says where it has got to.
  const lastSent = (d: DeviceInfo) =>
    history.find((e) => e.direction === 'sent' && e.kind === 'tab' && e.url === url && e.deviceId === d.id);
  return (
    <div>
      <h2>Send this tab to</h2>
      <div class="send">
        {devices.map((d) => (
          <button key={d.id} disabled={sending[d.id]} onClick={() => void sendTo(d)}>
            {sentLabel(d.name, lastSent(d))}
          </button>
        ))}
      </div>
      <div class="error" role="alert">
        {error}
      </div>
    </div>
  );
}

/** A send button's label: the device, or how the last send of this page to it went. Sending again is allowed. */
function sentLabel(name: string, entry: ShareEntry | undefined): string {
  switch (entry?.status) {
    case 'queued':
      return `Queued for ${name}`;
    case 'sent':
      return `Sent to ${name}`;
    case 'opened':
      return `Opened on ${name}`;
    default:
      return name;
  }
}

void isAndroid().then((android) => document.documentElement.classList.toggle('android', android));
render(<Popup />, document.querySelector<HTMLElement>('#app')!);
