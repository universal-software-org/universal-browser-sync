import { send } from '@/lib/messages';
import { Form } from '@/ui/components';
import { useBusy, useFields } from '@/ui/hooks';

import { useApp } from '../context';
import { DeviceNameField, OtherWays, useConnectionForm } from '../fields';
import { startServerAccess } from '../server-access';
import { PassphraseStrength, checkNewPassphrase } from '../passphrase';

export function Recover() {
  const { refresh } = useApp();
  const { serverUrl, setServerUrl, deviceName, setDeviceName } = useConnectionForm();
  const { values, field } = useFields({ login: '', recoveryKey: '', passphrase: '', confirmation: '' });
  const { login, recoveryKey, passphrase, confirmation } = values;
  const { busy, error, run } = useBusy();

  const submit = () => {
    // permissions.request must run synchronously inside the click's user gesture.
    const access = startServerAccess(serverUrl);
    void run(async () => {
      checkNewPassphrase(passphrase, confirmation, [login, serverUrl]);
      await access;
      await send('recover', { serverUrl, login, passphrase, recoveryKey, deviceName: deviceName.trim() });
      await refresh();
    });
  };

  return (
    <>
      <h2 class="screen-title">Recover your account</h2>
      <div class="card">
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
            <input type="text" autocomplete="username" required {...field('login')} />
          </label>
          <label>
            Recovery key
            <input type="text" required autocomplete="off" spellcheck={false} {...field('recoveryKey')} />
          </label>
          <label>
            New passphrase
            <input type="password" autocomplete="new-password" required {...field('passphrase')} />
          </label>
          <PassphraseStrength passphrase={passphrase} related={[login, serverUrl]} />
          <label>
            Confirm new passphrase
            <input type="password" autocomplete="new-password" required {...field('confirmation')} />
          </label>
          <DeviceNameField value={deviceName} onInput={setDeviceName} />
          <div class="row">
            <button class="primary" type="submit">
              Recover account
            </button>
          </div>
          <div class="error" role="alert">
            {error}
          </div>
        </Form>
        <OtherWays current="recover" />
      </div>
    </>
  );
}
