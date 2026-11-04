# Store listings (copy/paste)

Screenshots are in `store/screenshots/` (1280x800, plus the 440x280 promo tile). To make them again, run
`npm run store:screenshots` in `extension/`: it drives the real extension against a local server with sample
devices, tabs and history.

**Name:** Universal Browser Sync
**Category:** Chrome: Productivity (alt: Tools). Firefox: Tabs (alt: Privacy & Security, Bookmarks)
**Summary (<=132 chars):** End-to-end encrypted sync of open tabs, history and bookmarks between Firefox and Chrome, on a server you choose.

## Description

Universal Browser Sync keeps your open tabs, history and bookmarks in step between Firefox and Chrome, and sends
tabs and files to your other devices. Everything is encrypted in your browser before it leaves; the server stores
only ciphertext.

- Open tabs: see what is open on your other computers and your phone
- History (last 90 days) and bookmarks: full two-way sync between Firefox and Chrome
- Send a tab from the popup or the right-click menu, and send files of up to 1 GiB (or what your server allows)
- Encrypted receipts show when a tab you sent was opened or a file was saved
- Add a device by scanning a QR code, or sign in with your passphrase
- Firefox for Android: open tabs, and sending and receiving tabs and files
- Chrome on Android (tested on Vivaldi): everything above, with the Chrome Web Store build
- Choose what each device syncs

Universal Browser Sync needs a sync server. Run your own with Docker (one small Rust server and a SQLite file),
or use a hosted one. The server never sees your passphrase, URLs, titles or bookmarks.

Open source: https://github.com/universal-software-org/universal-browser-sync

## Single purpose

Sync the user's browser data (open tabs, history, bookmarks) between their own browsers, end-to-end encrypted,
and send tabs and files between them.

## Permission justifications (Chrome)

- **tabs:** Reads the URLs and titles of open tabs to sync them to the user's other devices, and opens tabs sent
  from another device.
- **storage:** Keeps the account, settings and sync state in the browser.
- **alarms:** Syncs every five minutes in case the push connection to the server was lost.
- **idle:** Uploads pending changes when the computer goes idle, and reconnects when it is used again.
- **contextMenus:** Adds "Send to device" to the right-click menu of pages and links.
- **notifications:** Says when a tab or file arrives from another device.
- **offscreen:** Received files are decrypted in the service worker; an offscreen document turns them into a
  download, as a service worker cannot create object URLs.
- **history (optional):** Requested only when the user turns on history sync.
- **bookmarks (optional):** Requested only when the user turns on bookmark sync.
- **downloads (optional):** Requested only when the user turns on receiving files, to save them to Downloads.
- **Host permissions (optional, `https://*/*`, `http://*/*`):** The sync server is chosen by the user, so its
  address is not known in advance. Access to that one origin is requested when the user signs in; plain `http`
  is accepted only for local and private-network addresses. No content scripts; pages are never read.
- **Remote code:** No. All code, including the WebAssembly cryptography, is in the package.

## Data usage disclosures (Chrome)

Data collected, as the store defines it (sent off the device), only to the sync server the user chooses, and
end-to-end encrypted before it is sent:

- **Web history:** open tabs and history, if turned on.
- **Personally identifiable information:** the login (an email address or a user name) the user signs up with.
- **Authentication information:** a key derived from the passphrase, never the passphrase itself.
- **Website content:** bookmarks, and files the user sends to their other devices.

Certify: not sold, not used for unrelated purposes, not used for creditworthiness.
Privacy policy URL: https://github.com/universal-software-org/universal-browser-sync/blob/master/PRIVACY.md

## Firefox (AMO)

- The manifest declares `data_collection_permissions`: `browsingActivity` (required) and `bookmarksInfo`
  (optional); keep them in step with what the extension sends.
- **Source code:** upload `universal-browser-sync-extension-<version>-sources.zip` from `npm run zip`. The
  reviewer builds with Node.js 24, Rust with the `wasm32-unknown-unknown` target and `wasm-pack`:
  `cd extension && npm ci && npm run build`.
- **Notes to the reviewer:** the WebAssembly module (`ubs_wasm_bg.wasm`) is the crate `crates/ubs-wasm`, built
  by `npm run wasm`. To try it, run a server with `npm run dev:server` and sign up against
  `http://localhost:8080`.
