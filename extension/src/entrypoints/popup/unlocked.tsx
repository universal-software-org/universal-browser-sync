import { useState } from 'preact/hooks';
import type { Browser } from 'wxt/browser';

import { isSyncableUrl } from '@/collections/tabs';
import type { DeviceInfo } from '@/lib/page-state';
import { type SignedInStatus, send } from '@/lib/messages';
import { type LastSync, type ShareEntry, devicesItem, lastSyncItem, shareHistoryItem } from '@/lib/page-state';
import { isInsecureServer } from '@/lib/server-url';
import { BrandTitle, Icon, UpdateNotice } from '@/ui/components';
import { DataViews } from '@/ui/data-views';
import { readLocal, writeLocal } from '@/ui/local-setting';
import { errorMessage, useStorageItem } from '@/ui/hooks';
import { pickerClosesPage } from '@/ui/page-link';
import { timeAgo, useNow } from '@/ui/time';

import { SettingsButton } from './settings-button';

/** The popup reopens on the tab it was left on. */
const VIEW_KEY = 'popupView';
const loadView = () => readLocal(VIEW_KEY);
const saveView = (view: string) => writeLocal(VIEW_KEY, view);

function syncText(s: LastSync | null | undefined, now: number): string {
  if (s?.error) return `Sync failed: ${s.error}`;
  if (s?.offline) return `Offline, will retry${s.at ? ` · synced ${timeAgo(s.at, now)}` : ''}`;
  return s?.at ? `Synced ${timeAgo(s.at, now)}` : 'Not synced yet';
}

export function Unlocked(props: {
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
  const [refresh, setRefresh] = useState(0);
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
      // What the tabs below show is loaded again with it.
      setRefresh((n) => n + 1);
    }
  };
  return (
    <>
      <div class="popup-header">
        <BrandTitle />
        <div class="header-actions">
          <SettingsButton />
          <button
            type="button"
            class="icon-button"
            aria-label="Lock"
            title="Lock sync"
            onClick={() => void send('lock', {}).then(props.onLocked)}
          >
            <Icon name="lock" />
          </button>
        </div>
      </div>
      <div class="sync-line" aria-live="polite">
        <span class={lastSync?.error ? 'dot bad' : lastSync?.at && !lastSync.offline ? 'dot' : 'dot idle'} />
        <span class={lastSync?.error ? 'sync-text error' : 'sync-text muted'}>{syncText(lastSync, now)}</span>
        <button
          type="button"
          class={syncing ? 'icon-button spinning' : 'icon-button'}
          title="Sync now"
          aria-label="Sync now"
          disabled={syncing}
          onClick={() => void sync()}
        >
          <Icon name="sync" />
        </button>
      </div>
      <div class="error" hidden={!isInsecureServer(props.status.serverUrl)}>
        Not encrypted in transit: this server uses http://.
      </div>
      <UpdateNotice />
      <SendTab active={props.active} initialDevices={props.devices} />
      <DataViews
        refresh={refresh}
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
    <div class="send-block">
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
