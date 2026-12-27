import { useCallback, useEffect, useState } from 'preact/hooks';

import { knownServers } from '@/lib/known-servers';
import { type Status, send } from '@/lib/messages';
import { accountItem } from '@/lib/page-state';
import { type OptionalPermission, availableCollections } from '@/lib/optional-permissions';
import { BrandTitle } from '@/ui/components';
import { errorMessage, useAsync } from '@/ui/hooks';

import { AppContext, type AppState, type Screen } from './context';
import { SignedIn } from './signed-in/SignedIn';
import { PairNew } from './signed-out/PairNew';
import { Recover } from './signed-out/Recover';
import { RecoveryKey } from './signed-out/RecoveryKey';
import { SignIn } from './signed-out/SignIn';

const screenFor = (status: Status): Screen =>
  status.state === 'signedOut' ? { name: 'signIn' } : { name: 'signedIn', status };

export function App() {
  const [screen, setScreen] = useState<Screen>();
  const [optionalCollections, setOptionalCollections] = useState<ReadonlySet<OptionalPermission>>(new Set());
  const [error, setError] = useState('');
  const servers = useAsync(knownServers).value;

  useEffect(() => {
    Promise.all([availableCollections(), send('getStatus', {})]).then(
      ([collections, status]) => {
        setOptionalCollections(collections);
        setScreen(screenFor(status));
      },
      (err: unknown) => setError(errorMessage(err)),
    );
  }, []);
  const refresh = useCallback(async () => setScreen(screenFor(await send('getStatus', {}))), []);

  // Signed out or into another account elsewhere (another device removed this one, or another
  // settings page): leave whatever this page shows for that account. A sign-in on this page
  // moves through its own screens instead.
  useEffect(
    () =>
      accountItem.watch((next, previous) => {
        if (!previous || next?.deviceToken === previous.deviceToken) return;
        if (next) void refresh();
        else setScreen({ name: 'signIn' });
      }),
    [refresh],
  );

  if (error) return <p class="error">{error}</p>;
  if (!screen) return null;
  const app: AppState = { refresh, go: setScreen, optionalCollections, knownServers: servers };
  return (
    <AppContext.Provider value={app}>
      {/* One shared list of servers signed in to before, offered by every server field. */}
      <datalist id="known-servers">
        {servers?.map((value) => (
          <option key={value} value={value} />
        ))}
      </datalist>
      {/* The same header signed out as signed in; the signed-in page adds the account to its own. */}
      {screen.name !== 'signedIn' && <BrandTitle />}
      {screen.name === 'signIn' && <SignIn />}
      {screen.name === 'pair' && <PairNew />}
      {screen.name === 'recover' && <Recover />}
      {screen.name === 'recoveryKey' && <RecoveryKey recoveryKey={screen.recoveryKey} />}
      {screen.name === 'signedIn' && (
        <SignedIn status={screen.status} onStatus={(status) => setScreen({ name: 'signedIn', status })} />
      )}
    </AppContext.Provider>
  );
}
