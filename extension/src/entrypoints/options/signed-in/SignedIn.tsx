import { useEffect, useState } from 'preact/hooks';

import { type SignedInStatus, send } from '@/lib/messages';
import { isInsecureServer } from '@/lib/server-url';
import { BrandTitle, ConfirmButton, Tabs, UpdateNotice } from '@/ui/components';
import { DATA_LABELS, DATA_VIEWS, DataPanel, type DataView, Panels, SharedLabel, useSharing } from '@/ui/data-views';
import { Shared } from '@/ui/shared';

import { useApp } from '../context';
import { ServerField } from '../fields';
import { About } from './About';
import { Devices } from './Devices';
import { ChangePassphrase, CollectionToggles, DeleteAccount, ReceiveFiles, StaySignedIn, Usage } from './sections';

type Tab = 'sync' | 'shared' | 'browse' | 'account';
/** Where the page is: a tab and, under Browse, which view. Kept in the URL hash, so it survives reloads. */
interface Route {
  tab: Tab;
  data: DataView;
}

function routeFor(hash: string, data: DataView = 'tabs'): Route {
  const view = DATA_VIEWS.find((v) => v === hash);
  if (view) return { tab: 'browse', data: view };
  return { tab: hash === 'shared' || hash === 'browse' || hash === 'account' ? hash : 'sync', data };
}

/** Draws at once; each section then loads its own data, all at the same time. */
export function SignedIn(props: { status: SignedInStatus; onStatus: (status: SignedInStatus) => void }) {
  const { status, onStatus } = props;
  const unlocked = status.state === 'unlocked';
  const [route, setRoute] = useState(() => routeFor(location.hash.slice(1)));
  // A new hash from outside (the background showing Shared) moves to that tab.
  useEffect(() => {
    const changed = () => setRoute((r) => routeFor(location.hash.slice(1), r.data));
    addEventListener('hashchange', changed);
    return () => removeEventListener('hashchange', changed);
  }, []);
  const go = (next: Route) => {
    const hash = next.tab === 'browse' ? next.data : next.tab === 'sync' ? '' : next.tab;
    history.replaceState(null, '', hash ? `#${hash}` : location.pathname);
    setRoute(next);
  };

  // Shared shows while there is another device to send to or receive from.
  const { canShare, waiting } = useSharing(unlocked);
  const tabs: readonly Tab[] = canShare ? ['sync', 'shared', 'browse', 'account'] : ['sync', 'browse', 'account'];
  const tab = tabs.includes(route.tab) ? route.tab : 'sync';
  const labels = { sync: 'Sync', shared: <SharedLabel waiting={waiting} />, browse: 'Browse', account: 'Account' };

  const panel = (id: Tab) => {
    if (id === 'sync') return <SyncPanel status={status} onStatus={onStatus} />;
    if (id === 'shared') return <Shared />;
    if (id === 'account') return <AccountPanel status={status} />;
    return (
      <>
        <Tabs
          segmented
          tabs={DATA_VIEWS.map((v) => [v, DATA_LABELS[v]] as const)}
          selected={route.data}
          onSelect={(data) => go({ tab: 'browse', data })}
        />
        <Panels ids={DATA_VIEWS} selected={route.data}>
          {(view) => <DataPanel view={view} unlocked={unlocked} />}
        </Panels>
      </>
    );
  };

  return (
    <>
      <header class="page-header">
        <BrandTitle />
        <button type="button" class="account-pill" title="Account" onClick={() => go({ ...route, tab: 'account' })}>
          <span class={unlocked ? 'dot' : 'dot idle'} />
          <span>{`Signed in as ${status.login}`}</span>
        </button>
      </header>
      <div class="error" hidden={!isInsecureServer(status.serverUrl)}>
        Not encrypted in transit: this server uses http://.
      </div>
      <UpdateNotice />
      <Tabs tabs={tabs.map((t) => [t, labels[t]] as const)} selected={tab} onSelect={(t) => go({ ...route, tab: t })} />
      <Panels ids={tabs} selected={tab}>
        {panel}
      </Panels>
    </>
  );
}

function SyncPanel({ status, onStatus }: { status: SignedInStatus; onStatus: (status: SignedInStatus) => void }) {
  const unlocked = status.state === 'unlocked';
  return (
    <>
      <section class="card">
        <div class="card-head">
          <h2>This device</h2>
          <span class="muted">{status.deviceName}</span>
        </div>
        {!unlocked && <p class="notice">Locked — unlock from the toolbar button.</p>}
        <CollectionToggles />
        <ReceiveFiles />
        <StaySignedIn status={status} onStatus={onStatus} unlocked={unlocked} />
      </section>
      {unlocked && <Devices status={status} onStatus={onStatus} />}
    </>
  );
}

function AccountPanel({ status }: { status: SignedInStatus }) {
  const { refresh } = useApp();
  const unlocked = status.state === 'unlocked';
  return (
    <>
      <section class="card">
        <h2>Account and server</h2>
        <div class="device-name">{status.login}</div>
        {/* The account's server with its reachability mark. */}
        <ServerField value={status.serverUrl} readOnly />
        {unlocked && <Usage />}
      </section>
      {unlocked && (
        <section class="card">
          <h2>Security</h2>
          <ChangePassphrase login={status.login} serverUrl={status.serverUrl} />
        </section>
      )}
      <section class="card danger-zone">
        <h2>Danger zone</h2>
        <ConfirmButton
          label="Sign out of this device"
          question="Sign out? This device stops syncing and is removed from your account."
          onConfirm={() => void send('logout', {}).then(refresh)}
        />
        {unlocked && <DeleteAccount login={status.login} />}
      </section>
      <About />
    </>
  );
}
