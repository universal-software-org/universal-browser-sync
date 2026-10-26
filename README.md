# Universal Browser Sync

End-to-end encrypted sync of **open tabs, history and bookmarks** between
Firefox and Chrome, plus **send tab to device**. A browser extension does all
encryption and merging; a Rust server stores only ciphertext.

- One account works across Firefox and Chrome.
- The server never sees your passphrase, URLs, titles or bookmarks.
- Self-host it with Docker, or run it as a multi-user hosted service.

## Repository

| Path                | What                                                                                                                                                                               |
| ------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `crates/ubs-crypto` | Key derivation, record encryption, device pairing (pure Rust)                                                                                                                      |
| `crates/ubs-wasm`   | The same crypto compiled to WebAssembly for the extension                                                                                                                          |
| `crates/ubs-proto`  | Wire types shared by server and clients                                                                                                                                            |
| `crates/ubs-server` | The sync server (axum + SQLite)                                                                                                                                                    |
| `crates/ubs-cli`    | Rust client library and the `ubs` command-line client                                                                                                                              |
| `extension/`        | The browser extension (WXT, TypeScript, Manifest V3)                                                                                                                               |
| `deploy/`           | Dockerfile and Unraid template for self-hosting (`docker-compose.yml` is at the repo root)                                                                                         |
| `docs/`             | [Architecture](docs/architecture.md), [self-hosting](docs/self-hosting.md), [protocol](docs/protocol.md), [cryptography](docs/crypto.md), [security audit](docs/security-audit.md) |

## Using it

1. Run a server (see [self-hosting](docs/self-hosting.md)), or use a hosted one.
2. Install the extension, open its settings, and create an account. The
   passphrase needs 12 or more characters and must not contain your login or
   the server's name; four or more unrelated words work well. Save the
   **recovery key** it shows: it is the only way back in if you forget the
   passphrase.
3. On your other browsers, either sign in with the passphrase or choose
   **Pair with a device** and scan (or type) the code that a signed-in browser
   shows under **Add a device**.

What syncs, per device (each can be switched off in settings):

- **Open tabs**: each device publishes its tabs. Private windows are never
  included. Switching it off removes this device's tabs from the server.
- **History**: the last 90 days; on Firefox, as far back as the server keeps
  records (90 days unless it allows more). Deleting specific pages propagates;
  "clear all history" stays local on purpose. Switching it off forgets this device's
  sync state; switching it back on queues local history again.
- **Bookmarks**: full two-way sync. Firefox's Bookmarks Menu appears in Chrome
  as a "Bookmarks Menu" folder under Other bookmarks. Switching it off forgets
  this device's sync state. Switching it back on matches the bookmarks you
  already have, including ones renamed or moved elsewhere meanwhile, instead
  of copying them; bookmarks deleted elsewhere meanwhile come back.
- **Send tab**: from the popup or the right-click menu.
- **Send files**: to a device that turned on **Receive files on this device**
  in its settings, from the **Shared** tab. Files are encrypted on
  the sending device and saved straight to the receiving browser's Downloads
  folder, with a notification. They wait on the server for up to 7 days,
  until the receiving browser is next online, and count against the
  account's storage until then.
- **Shared**: a list of the tabs and files this browser sent and received
  (not your browsing history), kept in memory until the browser closes. Files
  waiting to be saved on Android stay listed until saved or discarded. The
  receiving device sends back an encrypted receipt, so a sent item shows when
  it was opened, saved or refused.

The popup and the settings page have view-only **Open tabs**, **History** and
**Bookmarks** tabs. They show what is in your account, fetched when you open
them, even in a browser that doesn't sync that collection: Open tabs lists your
other devices' tabs whether or not this one shares its own. History loads
newest first as you scroll. What they show is kept in memory only, forgotten
on lock or restart; opening History or Bookmarks again fetches only what
changed since. If the server can't be reached, they show the last copy.

### Known limitations

- **Chrome cannot backdate history visits.** A page visited on another device
  appears in Chrome's history (and address-bar suggestions) at the time it
  synced. The real visit times are kept and reach Firefox correctly.
- **Bookmarklets** (`javascript:` bookmarks) stay on the device they were made
  on: syncing them would let one compromised device run code in the pages of
  all the others.
- **Bookmark separators** exist only in Firefox. Chrome keeps their place so
  it never deletes them, but does not show them.
- Bookmarks with `file:`, `place:` or `about:` URLs are not synced.
- Tombstones of deleted bookmarks are kept for 90 days. A device offline for
  longer re-reads all bookmarks when it returns and drops the ones that are
  gone, except those it edited while away, which it keeps.
- **Firefox for Android** syncs open tabs and send tab only: it has no history
  or bookmarks API for extensions. Use the popup to send a tab, as there is no
  right-click menu. Android pauses the browser in the background, so a tab sent
  to the phone arrives when the browser is next active. The Chrome build should
  run the same way on Chromium-based Android browsers with extension support
  (Brave, Vivaldi, Edge), but this is untested.
- **Files** are limited to 25 MiB each unless the server allows more (at most
  2 GiB), and go to the Downloads folder only. On Firefox, the popup's file
  picker would close the popup, so its **Shared** tab opens the
  settings page's instead. Firefox for Android can't save files from an
  extension's background, so a received file waits under **Shared**,
  which opens, with a **Save** button.
- Firefox's handling of long-lived WebSockets in MV3 background scripts has
  not been verified; if the push channel is suspended, the five-minute
  background sync still catches up.

## Development

Requirements: Rust (with the `wasm32-unknown-unknown` target), `wasm-pack`,
Node.js 24. No Docker needed: the server keeps its data in a SQLite file, and
tests and the dev server make their own.

```sh
# Rust: unit tests, server API scenarios against real SQLite databases, lints
cargo test --workspace --release
cargo clippy --workspace --all-targets

# Known vulnerabilities, licenses and sources of dependencies (deny.toml);
# CI also runs this weekly, with `npm audit` in extension/
cargo deny check advisories licenses sources

# Crypto parity between native Rust and WebAssembly
(cd crates/ubs-wasm && wasm-pack test --node --release)

cd extension
npm ci
npm run dev:server        # local server on http://localhost:8080 (data in target/dev-data)
npm run dev               # Chrome with the extension loaded; `npm run dev:firefox` for Firefox
npm test                  # extension tests against a throwaway server
npx playwright install --with-deps chromium
npm run test:e2e          # real Chromium against the server and the Rust CLI
npm run api:check         # fails if the TypeScript API types are stale
npm run build             # .output/chrome-mv3 and .output/firefox-mv3
```

The `ubs` CLI (`cargo run -p ubs-cli -- --help`) is a second client used by the
end-to-end tests; it is handy for poking at a server too.

Coverage and performance:

```sh
# Line coverage (CI requires 91% outside the CLI entry points)
cargo llvm-cov --workspace --html --ignore-filename-regex '(^|/)main\.rs$'

# Quick throughput benchmark: start `cargo run --release -p ubs-server --example dev_server`, then
cargo run --release -p ubs-server --example bench

# End-to-end load test with simulated browsers; reports go to target/loadtest
scripts/loadtest.sh ramp                  # add users until a latency or error limit breaks
scripts/loadtest.sh storm --users 5000    # every device reconnects and resyncs at once
scripts/loadtest.sh logins                # passphrase logins at rising concurrency
```

Results and what limits a single server are in
[docs/performance.md](docs/performance.md).

## License

The server (`ubs-server`), the extension and `ubs-wasm` are
[AGPL-3.0-or-later](LICENSE). You may use, modify and self-host them. If you
run a modified version as a network service, you must offer its source to that
service's users.

The protocol, crypto, client and storage-protocol crates (`ubs-proto`,
`ubs-crypto`, `ubs-cli`, `ubs-store-proto`, `ubs-store-conformance`) are
[Apache-2.0](LICENSE-APACHE), so other clients, tools and storage services can
build on them under any license. Contributions to a crate are accepted under that crate's
license.
