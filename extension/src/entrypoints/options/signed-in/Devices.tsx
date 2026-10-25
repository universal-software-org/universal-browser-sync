import { useEffect, useState } from 'preact/hooks';

import type { DeviceInfo } from '@/lib/device-meta';
import { type SignedInStatus, send } from '@/lib/messages';
import { devicesItem } from '@/lib/page-state';
import { errorMessage, useStorageItem } from '@/ui/hooks';
import { timeAgo, useNow } from '@/ui/time';

/** Ask again this long after a device was added: it sets its own name once it has synced. */
const AFTER_ADDING_MS = [0, 3000, 8000];

/**
 * The account's devices, each removable but this one. Shows the stored list at once and follows
 * it as the background refreshes it from the server.
 */
export function Devices(props: {
  status: SignedInStatus;
  onStatus: (status: SignedInStatus) => void;
  addedAt: number;
}) {
  const stored = useStorageItem(devicesItem);
  const [error, setError] = useState('');
  const [pending, setPending] = useState<string>();
  const now = useNow();

  const refreshList = () =>
    send('listDevices', {}).then(
      () => setError(''),
      (err: unknown) => setError(errorMessage(err)),
    );
  useEffect(() => void refreshList(), []);
  useEffect(() => {
    if (!props.addedAt) return;
    const timers = AFTER_ADDING_MS.map((ms) => setTimeout(() => void refreshList(), ms));
    return () => timers.forEach(clearTimeout);
  }, [props.addedAt]);

  /** Runs one device's action; the background refreshes the stored list after it. */
  const act = async (d: DeviceInfo, fn: () => Promise<unknown>) => {
    setPending(d.id);
    setError('');
    try {
      await fn();
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setPending(undefined);
    }
  };
  const remove = (d: DeviceInfo) => {
    if (!confirm(`Remove ${d.name}? It is signed out and stops syncing.`)) return;
    void act(d, () => send('removeDevice', { deviceId: d.id }));
  };
  const rename = (d: DeviceInfo) => {
    const name = prompt('New name for this device', d.name)?.trim();
    if (!name || name === d.name) return;
    void act(d, async () => {
      await send('renameDevice', { deviceId: d.id, name });
      // The page header shows this device's name too.
      if (d.current) props.onStatus({ ...props.status, deviceName: name });
    });
  };

  const devices = [...(stored ?? [])].sort((a, b) => a.name.localeCompare(b.name));
  return (
    <fieldset class="stack">
      <legend>Devices</legend>
      {devices.map((d) => (
        <div key={d.id} class="row">
          <div>
            <div>{d.current ? `${d.name} (this device)` : d.name}</div>
            <div class="muted">{`${d.browser ?? 'unknown browser'} · last seen ${timeAgo(d.last_seen, now)}`}</div>
          </div>
          <div class="row">
            <button disabled={pending === d.id} onClick={() => rename(d)}>
              Rename
            </button>
            {!d.current && (
              <button class="danger" disabled={pending === d.id} onClick={() => remove(d)}>
                Remove
              </button>
            )}
          </div>
        </div>
      ))}
      <div class="error" role="alert">
        {error}
      </div>
    </fieldset>
  );
}
