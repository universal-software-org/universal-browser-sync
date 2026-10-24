import { useState } from 'preact/hooks';

import type { Registration } from '@/background/server';
import { WRONG_LOGIN, send } from '@/lib/messages';
import { Form, SignOutNotice, Tabs } from '@/ui/components';
import { useBusy } from '@/ui/hooks';

import { useApp } from '../context';
import { OtherWays, ReplaceLocalField, ServerField, confirmReplace, useDeviceName, useServerUrl } from '../fields';
import { MIN_PASSPHRASE, checkNewPassphrase, requestServerAccess } from '../helpers';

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
  const [serverUrl, setServerUrl] = useServerUrl();
  const [login, setLogin] = useState('');
  const [passphrase, setPassphrase] = useState('');
  const [confirmation, setConfirmation] = useState('');
  const [invite, setInvite] = useState('');
  const [deviceName, setDeviceName] = useDeviceName();
  const [replace, setReplace] = useState(false);
  // Shown after a failed sign-in. It says nothing about whether the login exists.
  const [newHere, setNewHere] = useState(false);
  const { busy, error, run } = useBusy();

  const signup = mode === 'signup';
  const closed = signup && registration === 'closed';
  const switchMode = (m: Mode) => {
    setMode(m);
    setNewHere(false);
  };

  const submit = () => {
    setNewHere(false);
    if (!signup && !confirmReplace(replace)) return;
    // permissions.request must run synchronously inside the click's user gesture.
    // Replacing local data clears bookmarks and history, which needs those permissions too.
    const wipes = !signup && replace;
    const access = requestServerAccess(serverUrl, wipes ? [...optionalCollections] : []);
    access.catch(() => undefined); // reported by the await below
    void run(async () => {
      if (signup) checkNewPassphrase(passphrase, confirmation);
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
      <h1>Set up sync</h1>
      <SignOutNotice />
      <Form busy={busy} onSubmit={submit}>
        <Tabs tabs={MODES} selected={mode} onSelect={switchMode} />
        <ServerField
          value={serverUrl}
          onInput={setServerUrl}
          onCheck={(check) => setRegistration(check?.registration)}
        />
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
          Passphrase
          <input
            type="password"
            autocomplete={signup ? 'new-password' : 'current-password'}
            required
            value={passphrase}
            onInput={(e) => setPassphrase(e.currentTarget.value)}
          />
        </label>
        <label hidden={!signup}>
          Confirm passphrase
          <input
            type="password"
            autocomplete="new-password"
            required={signup}
            value={confirmation}
            onInput={(e) => setConfirmation(e.currentTarget.value)}
          />
        </label>
        {/* Ask for an invite only where one is needed, and say up front when sign-up is closed. */}
        <label hidden={!signup || registration === 'open' || registration === 'closed'}>
          <span>{registration === 'invite' ? 'Invite code' : 'Invite code (if required)'}</span>
          <input
            type="text"
            autocomplete="off"
            spellcheck={false}
            required={signup && registration === 'invite'}
            value={invite}
            onInput={(e) => setInvite(e.currentTarget.value)}
          />
        </label>
        <p class="error" hidden={!closed}>
          This server isn't accepting new accounts. Sign in instead, or ask whoever runs it.
        </p>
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
        <ReplaceLocalField checked={replace} onChange={setReplace} hidden={signup} />
        <p class="muted">
          {signup &&
            `Your passphrase encrypts everything before it leaves this browser. The server never sees it and cannot reset it. Use at least ${MIN_PASSPHRASE} characters.`}
        </p>
        <div class="row">
          <button class="primary" type="submit" disabled={closed}>
            {signup ? 'Create account' : 'Sign in'}
          </button>
        </div>
        <div class="error">{error}</div>
        <p class="muted" hidden={!newHere}>
          New here?{' '}
          <button type="button" class="link" onClick={() => switchMode('signup')}>
            Create an account
          </button>
        </p>
      </Form>
      <OtherWays current="signIn" />
    </>
  );
}
