import { useState } from 'preact/hooks';

import type { Registration } from '@/background/server';
import { WRONG_LOGIN, send } from '@/lib/messages';
import { Form, SignOutNotice, Tabs } from '@/ui/components';
import { useBusy, useFields } from '@/ui/hooks';

import { useApp } from '../context';
import {
  DeviceNameField,
  OtherWays,
  ReplaceConfirm,
  ReplaceLocalField,
  ServerField,
  useConnectionForm,
  useReplaceConfirm,
} from '../fields';
import { startServerAccess } from '../server-access';
import { PassphraseStrength, checkNewPassphrase } from '../passphrase';

type Mode = 'login' | 'signup';
const MODES = [
  ['login', 'Sign in'],
  ['signup', 'Create account'],
] as const;

export function SignIn() {
  const { refresh, go, optionalCollections } = useApp();
  const [mode, setMode] = useState<Mode>('login');
  // How the server says sign-up works; until it says, the invite field is optional.
  const [registration, setRegistration] = useState<Registration>();
  const { serverUrl, setServerUrl, deviceName, setDeviceName, replace, setReplace } = useConnectionForm();
  const { values, field } = useFields({ login: '', passphrase: '', confirmation: '', invite: '' });
  const { login, passphrase, confirmation, invite } = values;
  // Shown after a failed sign-in. It says nothing about whether the login exists.
  const [newHere, setNewHere] = useState(false);
  const { busy, error, run } = useBusy();

  const signup = mode === 'signup';
  const replacing = useReplaceConfirm(!signup && replace);
  const closed = signup && registration === 'closed';
  const switchMode = (m: Mode) => {
    setMode(m);
    setNewHere(false);
  };

  const submit = () => {
    setNewHere(false);
    if (!replacing.ok()) return;
    // permissions.request must run synchronously inside the click's user gesture.
    // Replacing local data clears bookmarks and history, which needs those permissions too.
    const wipes = !signup && replace;
    const access = startServerAccess(serverUrl, wipes ? [...optionalCollections] : []);
    void run(async () => {
      if (signup) checkNewPassphrase(passphrase, confirmation, [login, serverUrl]);
      await access;
      const creds = {
        serverUrl,
        login,
        passphrase,
        deviceName: deviceName.trim(),
        invite,
        replaceLocal: wipes,
      };
      if (signup) {
        const { recoveryKey } = await send('signup', creds);
        go({ name: 'recoveryKey', recoveryKey });
        return;
      }
      try {
        await send('login', creds);
      } catch (err) {
        setNewHere(err instanceof Error && err.message === WRONG_LOGIN);
        throw err;
      }
      await refresh();
    });
  };

  return (
    <>
      <h2 class="screen-title">Set up sync</h2>
      <SignOutNotice />
      <Tabs tabs={MODES} selected={mode} onSelect={switchMode} />
      <div class="card">
        <Form busy={busy} onSubmit={submit}>
          <ServerField
            value={serverUrl}
            onInput={setServerUrl}
            onCheck={(check) => setRegistration(check?.registration)}
          />
          <label>
            Login (email or username)
            <input type="text" autocomplete="username" required {...field('login')} />
          </label>
          <label>
            Passphrase
            <input
              type="password"
              autocomplete={signup ? 'new-password' : 'current-password'}
              required
              {...field('passphrase')}
            />
          </label>
          {signup && <PassphraseStrength passphrase={passphrase} related={[login, serverUrl]} />}
          <label hidden={!signup}>
            Confirm passphrase
            <input type="password" autocomplete="new-password" required={signup} {...field('confirmation')} />
          </label>
          {/* Ask for an invite only where one is needed, and say up front when sign-up is closed. */}
          <label hidden={!signup || registration === 'open' || registration === 'closed'}>
            <span>{registration === 'invite' ? 'Invite code' : 'Invite code (if required)'}</span>
            <input
              type="text"
              autocomplete="off"
              spellcheck={false}
              required={signup && registration === 'invite'}
              {...field('invite')}
            />
          </label>
          <p class="error" hidden={!closed}>
            This server isn't accepting new accounts. Sign in instead, or ask whoever runs it.
          </p>
          <DeviceNameField value={deviceName} onInput={setDeviceName} />
          <ReplaceLocalField checked={replace} onChange={setReplace} hidden={signup} />
          <div class="row">
            <button class="primary" type="submit" disabled={closed || replacing.asking}>
              {signup ? 'Create account' : 'Sign in'}
            </button>
          </div>
          <ReplaceConfirm confirm={replacing} />
          <div class="error" role="alert">
            {error}
          </div>
          <p class="muted" hidden={!newHere}>
            New here?{' '}
            <button type="button" class="link" onClick={() => switchMode('signup')}>
              Create an account
            </button>
          </p>
        </Form>
        <OtherWays current="signIn" />
      </div>
    </>
  );
}
