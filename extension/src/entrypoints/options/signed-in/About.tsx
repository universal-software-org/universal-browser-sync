import { browser } from 'wxt/browser';

import { SOURCE } from '../links';

/** What this is, which version, and where to find the source and licences. */
export function About() {
  return (
    <footer class="about">
      <p>Universal Browser Sync v{browser.runtime.getManifest().version} · a Universal Software project by Kenny Do</p>
      <p>
        Syncs open tabs, history and bookmarks between your browsers, end-to-end encrypted: the server only ever holds
        data it cannot read, and your passphrase never leaves this device.
      </p>
      <p class="about-links">
        <a href={SOURCE} target="_blank" rel="noopener noreferrer">
          Source code and issues
        </a>
        <a href={`${SOURCE}/blob/master/docs/crypto.md`} target="_blank" rel="noopener noreferrer">
          How it is encrypted
        </a>
      </p>
      <p>GNU AGPL 3.0 or later; the protocol and crypto libraries are Apache 2.0.</p>
    </footer>
  );
}
