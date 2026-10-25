import { useState } from 'preact/hooks';

import { send } from '@/lib/messages';
import { CopyButton, Form } from '@/ui/components';
import { useBusy } from '@/ui/hooks';

import { useApp } from '../context';
import { OtherWays, useDeviceName, useServerUrl } from '../fields';
import { requestServerAccess } from '../helpers';
import { PassphraseStrength, checkNewPassphrase } from '../passphrase';

export function Recover() {
  const { refresh } = useApp();
  const [serverUrl, setServerUrl] = useServerUrl();
  const [login, setLogin] = useState('');
  const [recoveryKey, setRecoveryKey] = useState('');
  const [passphrase, setPassphrase] = useState('');
  const [confirmation, setConfirmation] = useState('');
  const [deviceName, setDeviceName] = useDeviceName();
  const { busy, error, run } = useBusy();

  const submit = () => {
    // permissions.request must run synchronously inside the click's user gesture.
    const access = requestServerAccess(serverUrl);
    access.catch(() => undefined); // reported by the await below
    void run(async () => {
      checkNewPassphrase(passphrase, confirmation, [login, serverUrl]);
      await access;
      await send('recover', { serverUrl, login, passphrase, recoveryKey, deviceName: deviceName.trim() });
      await refresh();
    });
  };

  return (
    <>
      <h1>Recover your account</h1>
      <p class="muted">Use the recovery key you saved when creating the account, and choose a new passphrase.</p>
      <Form busy={busy} onSubmit={submit}>
        <label>
          Server
          <input
            type="url"
            placeholder="https://sync.example.com"
            required
            autocomplete="on"
            list="known-servers"
            value={serverUrl}
            onInput={(e) => setServerUrl(e.currentTarget.value)}
          />
        </label>
        <label>
          Login (email or username)
          <input
            type="text"
            autocomplete="username"
            required
            value={login}
            onInput={(e) => setLogin(e.currentTarget.value)}
          />
        </label>
        <label>
          Recovery key
          <input
            type="text"
            required
            autocomplete="off"
            spellcheck={false}
            value={recoveryKey}
            onInput={(e) => setRecoveryKey(e.currentTarget.value)}
          />
        </label>
        <label>
          New passphrase
          <input
            type="password"
            autocomplete="new-password"
            required
            value={passphrase}
            onInput={(e) => setPassphrase(e.currentTarget.value)}
          />
        </label>
        <PassphraseStrength passphrase={passphrase} related={[login, serverUrl]} />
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
          Name for this device
          <input
            type="text"
            required
            maxLength={64}
            value={deviceName}
            onInput={(e) => setDeviceName(e.currentTarget.value)}
          />
        </label>
        <button class="primary" type="submit">
          Recover account
        </button>
        <div class="error" role="alert">
          {error}
        </div>
      </Form>
      <OtherWays current="recover" />
    </>
  );
}

export function RecoveryKey({ recoveryKey }: { recoveryKey: string }) {
  const { refresh } = useApp();
  return (
    <>
      <h1>Save your recovery key</h1>
      <p>
        If you forget your passphrase, this key is the only way to get your data back. It is shown once. Store it
        somewhere safe, such as a password manager.
      </p>
      <div class="recovery">{recoveryKey}</div>
      <div class="row recovery-actions">
        <CopyButton text={recoveryKey} />
        <button class="primary" onClick={() => void refresh()}>
          I saved it
        </button>
      </div>
    </>
  );
}
