import { browser } from 'wxt/browser';

const WEBSITE = 'https://universalsoftware.org';
const SOURCE = 'https://github.com/universal-software-org/universal-browser-sync';

/** What this is, which version, and where to find the source and licences. */
export function About() {
  return (
    <>
      <section>
        <h2>About</h2>
        <p>
          Universal Browser Sync <span class="muted">v{browser.runtime.getManifest().version}</span>
        </p>
        <p>
          A{' '}
          <a href={WEBSITE} target="_blank" rel="noopener noreferrer">
            Universal Software
          </a>{' '}
          project by Kenny Do
        </p>
        <p class="muted">
          Syncs open tabs, history and bookmarks between your browsers, end-to-end encrypted: the server only ever holds
          data it cannot read, and your passphrase never leaves this device.
        </p>
      </section>
      <section>
        <h2>Links and licences</h2>
        <p>
          <a href={SOURCE} target="_blank" rel="noopener noreferrer">
            Source code and issues
          </a>
          {' · '}
          <a href={`${SOURCE}/blob/master/docs/crypto.md`} target="_blank" rel="noopener noreferrer">
            How it is encrypted
          </a>
          {' · '}
          <a href={WEBSITE} target="_blank" rel="noopener noreferrer">
            Website
          </a>
        </p>
        <p class="muted">
          GNU Affero General Public License v3.0 or later; the protocol and crypto libraries are Apache 2.0. See the
          source for the full licences.
        </p>
      </section>
    </>
  );
}
