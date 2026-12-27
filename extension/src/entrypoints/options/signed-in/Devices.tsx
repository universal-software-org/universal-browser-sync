import { useEffect, useRef, useState } from 'preact/hooks';

import type { DeviceInfo } from '@/lib/page-state';
import { type SignedInStatus, send } from '@/lib/messages';
import { devicesItem } from '@/lib/page-state';
import { ConfirmButton } from '@/ui/components';
import { errorMessage, useStorageItem } from '@/ui/hooks';
import { timeAgo, useNow } from '@/ui/time';

import { AddDevice } from './AddDevice';

/** Ask again this long after a device was added: it sets its own name once it has synced. */
const AFTER_ADDING_MS = [0, 3000, 8000];

/**
 * The account's devices, each removable but this one, and the way to pair another. Shows the stored
 * list at once and follows it as the background refreshes it from the server.
 */
export function Devices(props: { status: SignedInStatus; onStatus: (status: SignedInStatus) => void }) {
  const stored = useStorageItem(devicesItem);
  const [addedAt, setAddedAt] = useState(0);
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
    if (!addedAt) return;
    const timers = AFTER_ADDING_MS.map((ms) => setTimeout(() => void refreshList(), ms));
    return () => timers.forEach(clearTimeout);
  }, [addedAt]);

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
  const remove = (d: DeviceInfo) => void act(d, () => send('removeDevice', { deviceId: d.id }));
  const rename = (d: DeviceInfo, name: string) => {
    if (!name || name === d.name) return;
    void act(d, async () => {
      await send('renameDevice', { deviceId: d.id, name });
      // The "This device" card shows this device's name too.
      if (d.current) props.onStatus({ ...props.status, deviceName: name });
    });
  };

  const devices = [...(stored ?? [])].sort((a, b) => a.name.localeCompare(b.name));
  return (
    <section class="card">
      <AddDevice
        title={devices.length ? `Devices (${devices.length})` : 'Devices'}
        onAdded={() => setAddedAt(Date.now())}
      />
      {devices.map((d) => (
        <DeviceRow
          key={d.id}
          device={d}
          now={now}
          busy={pending === d.id}
          onRename={(name) => rename(d, name)}
          onRemove={() => remove(d)}
        />
      ))}
      <div class="error" role="alert">
        {error}
      </div>
    </section>
  );
}

function DeviceRow(props: {
  device: DeviceInfo;
  now: number;
  busy: boolean;
  onRename: (name: string) => void;
  onRemove: () => void;
}) {
  const d = props.device;
  const [name, setName] = useState<string>();
  const editing = name !== undefined;
  const input = useRef<HTMLInputElement>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const edited = useRef(false);
  useEffect(() => {
    if (editing) input.current?.select();
    else if (edited.current) trigger.current?.focus();
    edited.current = editing;
  }, [editing]);
  return (
    <div class="device-row">
      {editing ? (
        <form
          class="rename"
          onSubmit={(e) => {
            e.preventDefault();
            props.onRename(name.trim());
            setName(undefined);
          }}
          onKeyDown={(e) => e.key === 'Escape' && setName(undefined)}
        >
          <input
            ref={input}
            type="text"
            aria-label={`New name for ${d.name}`}
            required
            maxLength={64}
            value={name}
            onInput={(e) => setName(e.currentTarget.value)}
          />
          <button type="submit" class="primary">
            Save
          </button>
          <button type="button" onClick={() => setName(undefined)}>
            Cancel
          </button>
        </form>
      ) : (
        <>
          <div class="device-info">
            <div>
              <span class="device-name">{d.name}</span>
              {d.current && <span class="tag">This device</span>}
            </div>
            <div class="muted">{`${d.browser ?? 'unknown browser'} · last seen ${timeAgo(d.last_seen, props.now)}`}</div>
          </div>
          <div class="actions">
            <button
              type="button"
              ref={trigger}
              aria-label={`Rename ${d.name}`}
              disabled={props.busy}
              onClick={() => setName(d.name)}
            >
              Rename
            </button>
            {!d.current && (
              <ConfirmButton
                label="Remove"
                ariaLabel={`Remove ${d.name}`}
                question="Remove? It is signed out and stops syncing."
                disabled={props.busy}
                onConfirm={props.onRemove}
              />
            )}
          </div>
        </>
      )}
    </div>
  );
}
