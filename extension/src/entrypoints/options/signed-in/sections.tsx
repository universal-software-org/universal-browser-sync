// The smaller sections of the signed-in settings. Each loads what it needs on its own.
import { useState } from 'preact/hooks';
import { browser } from 'wxt/browser';

import { type SignedInStatus, send } from '@/lib/messages';
import { knowsPermission } from '@/lib/optional-permissions';
import { historyWindowMs } from '@/collections/history';
import { accountLimitsItem, lastSyncItem, receiveFilesItem } from '@/lib/page-state';
import type { CollectionSettings } from '@/lib/storage';
import { Form } from '@/ui/components';
import { errorMessage, useAsync, useBusy, useStorageItem } from '@/ui/hooks';
import { fileLimit, formatSize } from '@/ui/size';

import { useApp } from '../context';
import { PassphraseStrength, checkNewPassphrase } from '../passphrase';

export function StaySignedIn(props: {
  status: SignedInStatus;
  onStatus: (status: SignedInStatus) => void;
  unlocked: boolean;
}) {
  const [error, setError] = useState('');
  const change = async (box: HTMLInputElement) => {
    const enabled = box.checked;
    setError('');
    try {
      await send('setStaySignedIn', { enabled });
      props.onStatus({ ...props.status, staySignedIn: enabled });
    } catch (err) {
      box.checked = !enabled;
      setError(errorMessage(err));
    }
  };
  return (
    <fieldset class="stack">
      <legend>Unlocking</legend>
      <label class="check">
        <input
          type="checkbox"
          checked={props.status.staySignedIn}
          disabled={!props.unlocked}
          onChange={(e) => void change(e.currentTarget)}
        />
        Stay signed in on this device
      </label>
      <div class="muted">
        Keeps sync unlocked after the browser restarts or the extension reloads, so you are not asked for your
        passphrase. Anyone who can use this browser profile, or copy its files (a backup, say), can then read your
        synced data. Use "Lock" to turn it off for now.
      </div>
      <div class="error" role="alert">
        {error}
      </div>
    </fieldset>
  );
}

// History, bookmarks and downloads are optional permissions only in release builds; other
// builds list them as required (wxt.config.ts), and Firefox refuses to request those.
const PERMISSIONS_OPTIONAL = import.meta.env.MODE === 'production';

const COLLECTION_LABELS = {
  tabs: 'Open tabs',
  history: 'History',
  bookmarks: 'Bookmarks',
} as const;
type Collection = keyof typeof COLLECTION_LABELS;

export function CollectionToggles() {
  const { optionalCollections } = useApp();
  const limits = useStorageItem(accountLimitsItem);
  const denied = (name: Collection) => limits?.deniedCollections.includes(name) ?? false;
  const historyDays = Math.round(
    historyWindowMs(limits?.retentionDays ?? 90, import.meta.env.BROWSER === 'firefox') / (24 * 3600 * 1000),
  );
  const loaded = useAsync(() => send('getSettings', {}));
  const [saved, setSaved] = useState<CollectionSettings>();
  const [error, setError] = useState('');
  const settings = saved ?? loaded.value;
  const shown = (Object.keys(COLLECTION_LABELS) as Collection[]).filter(
    (name) => name === 'tabs' || optionalCollections.has(name),
  );

  const toggle = async (name: Collection, box: HTMLInputElement) => {
    const on = box.checked;
    const optional = PERMISSIONS_OPTIONAL && (name === 'history' || name === 'bookmarks');
    const before = settings!;
    setError('');
    // Shown at once, so a re-render while it saves (the limits arriving, say) doesn't undo the click.
    setSaved({ ...before, [name]: on });
    try {
      // permissions.request must be the first await, inside the click's user gesture.
      if (optional && on && !(await browser.permissions.request({ permissions: [name] }))) {
        throw new Error(`Permission to read and change your ${name} was denied`);
      }
      // A mobile browser can grant a permission whose API it doesn't have.
      if (optional && on && browser[name] === undefined) {
        await browser.permissions.remove({ permissions: [name] }).catch(() => false);
        throw new Error(`This browser can't sync ${name}`);
      }
      setSaved(await send('setSettings', { settings: { ...before, [name]: on } }));
      // Give the permission back when the collection is turned off.
      if (optional && !on) await browser.permissions.remove({ permissions: [name] }).catch(() => false);
    } catch (err) {
      setSaved(before);
      box.checked = !on;
      setError(errorMessage(err));
    }
  };

  return (
    <fieldset class="stack">
      <legend>Sync on this device</legend>
      {settings && !shown.some((name) => settings[name]) && (
        <div class="muted">Nothing syncs on this device yet. Choose what to sync.</div>
      )}
      {settings &&
        shown.map((name) => (
          <div key={name}>
            <label class="check">
              <input
                type="checkbox"
                checked={settings[name] && !denied(name)}
                disabled={denied(name)}
                onChange={(e) => void toggle(name, e.currentTarget)}
              />
              {name === 'history' ? `History (last ${historyDays} days)` : COLLECTION_LABELS[name]}
            </label>
            {denied(name) && <div class="muted">Not included in this account.</div>}
            {/* Chromium's history API cannot set a visit time, so imported visits are dated when they arrive. */}
            {name === 'history' && !denied(name) && import.meta.env.BROWSER !== 'firefox' && (
              <div class="muted">
                This browser cannot set past visit dates, so history from other devices shows as visited today. It still
                helps address-bar suggestions.
              </div>
            )}
          </div>
        ))}
      {shown.length < Object.keys(COLLECTION_LABELS).length && (
        <div class="muted">History and bookmarks can't sync in this browser.</div>
      )}
      <div class="error" role="alert">
        {error || loaded.error}
      </div>
    </fieldset>
  );
}

/** Lets the account's other devices send files here; they go straight to Downloads. */
export function ReceiveFiles() {
  const limits = useStorageItem(accountLimitsItem);
  const stored = useStorageItem(receiveFilesItem);
  // The click, shown at once while it saves; the stored value after.
  const [clicked, setClicked] = useState<boolean>();
  const enabled = clicked ?? stored;
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const maxFileBytes = limits?.maxFileBytes ?? 0;
  // Unknown until the limits are first fetched (the Usage section asks).
  const known = (limits?.fetchedAt ?? 0) > 0;
  const off = known && maxFileBytes <= 0;
  // Without a downloads permission to ask for, files are saved from a page instead.
  const fromPage = !(useAsync(() => knowsPermission('downloads')).value ?? true);
  const syncedAt = useStorageItem(lastSyncItem)?.at;
  const usage = useAsync(() => send('getUsage', {}), [syncedAt]).value;
  const limit = fileLimit(maxFileBytes, usage);

  const toggle = async (box: HTMLInputElement) => {
    const on = box.checked;
    setError('');
    setBusy(true);
    setClicked(on);
    try {
      // permissions.request must be the first await, inside the click's user gesture.
      const ask = PERMISSIONS_OPTIONAL && !fromPage;
      if (on && ask && !(await browser.permissions.request({ permissions: ['downloads'] }))) {
        throw new Error('Permission to save downloads was denied');
      }
      await send('setReceiveFiles', { enabled: on });
      // Given back when turned off.
      if (!on && ask) await browser.permissions.remove({ permissions: ['downloads'] }).catch(() => false);
    } catch (err) {
      box.checked = !on;
      setError(errorMessage(err));
    } finally {
      setClicked(undefined);
      setBusy(false);
    }
  };

  return (
    <fieldset class="stack">
      <legend>Files</legend>
      <label class="check">
        <input
          type="checkbox"
          checked={enabled === true && !off}
          disabled={busy || off || !known || enabled === undefined}
          onChange={(e) => void toggle(e.currentTarget)}
        />
        Receive files on this device
      </label>
      {off ? (
        <div class="muted">This server doesn't allow sending files.</div>
      ) : (
        <div class="muted">
          {`Your other devices can send files${maxFileBytes > 0 ? ` up to ${formatSize(limit.bytes)}` : ''} here${limit.byStorage ? ', the storage left on the server' : ''}. `}
          {fromPage
            ? "Each one waits under Shared until you save it, so you choose what's kept."
            : "They're saved to your Downloads folder as soon as they arrive, so only turn this on if you trust all your signed-in devices."}
        </div>
      )}
      <div class="error" role="alert">
        {error}
      </div>
    </fieldset>
  );
}

export function ChangePassphrase({ login, serverUrl }: { login: string; serverUrl: string }) {
  const [current, setCurrent] = useState('');
  const [next, setNext] = useState('');
  const [confirmation, setConfirmation] = useState('');
  const [signOutOthers, setSignOutOthers] = useState(true);
  const [done, setDone] = useState('');
  const { busy, error, run } = useBusy();
  const submit = () => {
    setDone('');
    void run(async () => {
      checkNewPassphrase(next, confirmation, [login, serverUrl]);
      await send('changePassphrase', { current, next, signOutOthers });
      setCurrent('');
      setNext('');
      setConfirmation('');
      setSignOutOthers(true);
      setDone(
        signOutOthers
          ? 'Passphrase changed. Other devices are signed out.'
          : 'Passphrase changed. Your other devices pick it up on their next sync.',
      );
    });
  };
  return (
    <details>
      <summary>Change passphrase</summary>
      <Form busy={busy} onSubmit={submit}>
        <label>
          Current passphrase
          <input
            type="password"
            autocomplete="current-password"
            required
            value={current}
            onInput={(e) => setCurrent(e.currentTarget.value)}
          />
        </label>
        <label>
          New passphrase
          <input
            type="password"
            autocomplete="new-password"
            required
            value={next}
            onInput={(e) => setNext(e.currentTarget.value)}
          />
        </label>
        <PassphraseStrength passphrase={next} related={[login, serverUrl]} />
        <label>
          Confirm new passphrase
          <input
            type="password"
            autocomplete="new-password"
            required
            value={confirmation}
            onInput={(e) => setConfirmation(e.currentTarget.value)}
          />
        </label>
        <label>
          <input type="checkbox" checked={signOutOthers} onChange={(e) => setSignOutOthers(e.currentTarget.checked)} />
          {' Sign out all other devices (recommended if one may have been lost or compromised)'}
        </label>
        <button type="submit">Change passphrase</button>
        <div class="error" role="alert">
          {error}
        </div>
        <div class="muted">{done}</div>
      </Form>
    </details>
  );
}

export function Usage() {
  // Reloads after each sync, which is when the usage changes (a collection turned on uploads).
  const syncedAt = useStorageItem(lastSyncItem)?.at;
  const { value } = useAsync(() => send('getUsage', {}), [syncedAt]);
  // Offline: not worth an error here.
  if (!value) return null;
  return <div class="muted">{`Storage: ${formatSize(value.usedBytes)} of ${formatSize(value.quotaBytes)} used`}</div>;
}

export function DeleteAccount({ login }: { login: string }) {
  const { refresh } = useApp();
  const [confirmLogin, setConfirmLogin] = useState('');
  const [passphrase, setPassphrase] = useState('');
  const { busy, error, run } = useBusy();
  const submit = () =>
    void run(async () => {
      await send('deleteAccount', { confirmLogin, passphrase });
      await refresh();
    });
  return (
    <details>
      <summary>Delete account</summary>
      <Form busy={busy} onSubmit={submit}>
        <p>
          Deletes your account and everything synced from the server, and signs out every device. Data on your devices
          stays. This cannot be undone.
        </p>
        <label>
          Type your login to confirm
          <input
            type="text"
            autocomplete="off"
            placeholder={login}
            value={confirmLogin}
            onInput={(e) => setConfirmLogin(e.currentTarget.value)}
          />
        </label>
        <label>
          Passphrase
          <input
            type="password"
            autocomplete="current-password"
            required
            value={passphrase}
            onInput={(e) => setPassphrase(e.currentTarget.value)}
          />
        </label>
        <button type="submit" class="danger">
          Delete account
        </button>
        <div class="error" role="alert">
          {error}
        </div>
      </Form>
    </details>
  );
}
