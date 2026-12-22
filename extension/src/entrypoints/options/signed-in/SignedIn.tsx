import { useEffect, useState } from 'preact/hooks';

import { type SignedInStatus, send } from '@/lib/messages';
import { BrandTitle, UpdateNotice } from '@/ui/components';
import { DataViews } from '@/ui/data-views';

import { useApp } from '../context';
import { ServerField } from '../fields';
import { About } from './About';
import { AddDevice } from './AddDevice';
import { Devices } from './Devices';
import { ChangePassphrase, CollectionToggles, DeleteAccount, ReceiveFiles, StaySignedIn, Usage } from './sections';

/** Draws at once; each section then loads its own data, all at the same time. */
export function SignedIn(props: { status: SignedInStatus; onStatus: (status: SignedInStatus) => void }) {
  const { status, onStatus } = props;
  const { refresh } = useApp();
  const unlocked = status.state === 'unlocked';
  const [addedAt, setAddedAt] = useState(0);
  const [hash, setHash] = useState(() => location.hash.slice(1));
  useEffect(() => {
    const changed = () => setHash(location.hash.slice(1));
    addEventListener('hashchange', changed);
    return () => removeEventListener('hashchange', changed);
  }, []);

  const options = (
    <>
      <div class="muted">{`This device: ${status.deviceName}`}</div>
      {!unlocked && <div class="muted">Locked — unlock from the toolbar button.</div>}
      <StaySignedIn status={status} onStatus={onStatus} unlocked={unlocked} />
      <CollectionToggles />
      <ReceiveFiles />
      {unlocked && <AddDevice onAdded={() => setAddedAt(Date.now())} />}
      {unlocked && <Devices status={status} onStatus={onStatus} addedAt={addedAt} />}
      {unlocked && <ChangePassphrase login={status.login} serverUrl={status.serverUrl} />}
      {unlocked && <Usage />}
      {unlocked && <DeleteAccount login={status.login} />}
      <button
        onClick={() => {
          if (confirm('Sign out? This device stops syncing and is removed from your account.')) {
            void send('logout', {}).then(refresh);
          }
        }}
      >
        Sign out of this device
      </button>
    </>
  );
  return (
    <>
      <BrandTitle />
      <div class="stack">
        <div>
          Signed in as <strong>{status.login}</strong>
        </div>
        {/* The account's server with its reachability mark. */}
        <ServerField value={status.serverUrl} readOnly />
        <UpdateNotice />
        <DataViews
          options={options}
          about={<About />}
          unlocked={unlocked}
          // The open tab lives in the URL hash, not in storage, so it survives reloads. A new hash
          // from outside (the background showing Shared) starts over on that tab.
          key={hash}
          initial={hash}
          onSelect={(view) => history.replaceState(null, '', view === 'options' ? location.pathname : `#${view}`)}
        />
      </div>
    </>
  );
}
