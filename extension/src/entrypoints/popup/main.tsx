import '@/lib/ui.css';
import { render } from 'preact';
import { useEffect, useState } from 'preact/hooks';
import { browser, type Browser } from 'wxt/browser';

import type { DeviceInfo } from '@/lib/page-state';
import { type SignedInStatus, type Status, send } from '@/lib/messages';
import { isAndroid } from '@/lib/platform';
import { accountItem, devicesItem } from '@/lib/page-state';
import { BrandTitle, Form, SignOutNotice } from '@/ui/components';
import { useAsync, useBusy } from '@/ui/hooks';

import { SettingsButton, openSettings } from './settings-button';
import { Unlocked } from './unlocked';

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
    <div class="stack">
      <BrandTitle />
      <SignOutNotice />
      <div class="card">
        <p class="muted">Sync tabs, history and bookmarks, end-to-end encrypted.</p>
        <div class="row">
          <button class="primary" onClick={openSettings}>
            Sign in or create account
          </button>
        </div>
      </div>
    </div>
  );
}

function Locked({ status, onUnlocked }: { status: SignedInStatus; onUnlocked: () => void }) {
  const [passphrase, setPassphrase] = useState('');
  const { busy, error, run } = useBusy();
  return (
    <div class="stack">
      <div class="popup-header">
        <BrandTitle />
        <SettingsButton />
      </div>
      <div class="card">
        <h2 class="screen-title">Sync is locked</h2>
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
          <div class="row">
            <button class="primary" type="submit">
              Unlock
            </button>
          </div>
          <div class="error" role="alert">
            {error}
          </div>
        </Form>
      </div>
    </div>
  );
}

void isAndroid().then((android) => document.documentElement.classList.toggle('android', android));
render(<Popup />, document.querySelector<HTMLElement>('#app')!);
