# Universal Browser Sync

End-to-end encrypted sync of **open tabs, history and bookmarks** between
Firefox and Chrome, plus **sending tabs and files** to your other devices. A
browser extension does all encryption and merging; a Rust server stores only
ciphertext.

<a href="https://chromewebstore.google.com/detail/universal-browser-sync/licibgeochmhgncjodbbjmgobeicekgl"><img src="https://developer.chrome.com/static/docs/webstore/branding/image/iNEddTyWiMfLSwFD6qGq.png" alt="Available in the Chrome Web Store" height="58"></a>
<a href="https://addons.mozilla.org/en-US/firefox/addon/universal-browser-sync/"><img src="https://blog.mozilla.org/addons/files/2020/04/get-the-addon-fx-apr-2020.svg" alt="Get the add-on for Firefox" height="58"></a>

- One account works across Firefox and Chrome.
- The server never sees your passphrase, URLs, titles or bookmarks.
- Self-host it with Docker, or run it as a multi-user hosted service.

![Open tabs from your other devices, in the popup](store/screenshots/1-open-tabs.png)

|                                                      |                                                            |                                                         |
| ---------------------------------------------------- | ---------------------------------------------------------- | ------------------------------------------------------- |
| ![Send tabs and files](store/screenshots/2-send.png) | ![Pairing with a QR code](store/screenshots/3-pairing.png) | ![Firefox for Android](store/screenshots/4-android.png) |

## Features

| Feature                                          | Chrome                       | Firefox                        | Firefox for Android                  | Chrome on Android ⁵       | `ubs` CLI                     |
| ------------------------------------------------ | ---------------------------- | ------------------------------ | ------------------------------------ | ------------------------- | ----------------------------- |
| Sync open tabs                                   | ✅                            | ✅                              | ✅                                    | ✅                         | ⚠️ raw records (`get`, `put`) |
| Sync history (90 days)                           | ✅ ¹                          | ✅                              | ❌ no history API                     | ✅ ¹                       | ⚠️ raw records                |
| Sync bookmarks                                   | ✅                            | ✅                              | ❌ no bookmarks API                   | ✅                         | ⚠️ raw records                |
| Browse the account's tabs, history and bookmarks | ✅                            | ✅                              | ✅                                    | ✅                         | ✅ `get`                       |
| Send a tab                                       | ✅ popup, right-click         | ✅ popup, right-click           | ✅ popup                              | ✅ popup                   | ✅ `send-tab`                  |
| Receive a tab                                    | ✅ opens, with a notification | ✅ opens, with a notification   | ✅ when Firefox is open ²             | ✅ when Vivaldi is open ²  | ⚠️ listed by `commands`       |
| Send files                                       | ✅ popup                      | ✅ settings page ³              | ✅ settings page ³                    | ✅ popup                   | ✅ `send-file`                 |
| Receive files                                    | ✅ to Downloads               | ✅ to Downloads                 | ✅ wait under **Shared** for **Save** | ✅ to Downloads            | ✅ `commands --save-to`        |
| Delivery receipts (opened, saved, refused)       | ✅                            | ✅                              | ✅                                    | ✅                         | ⚠️ shown, not sent            |
| Add a device by QR code                          | ✅ camera                     | ✅ camera or a photo            | ✅ a photo of the code                | ✅ camera or a photo       | ✅ `pair-offer`, `pair-join`   |
| Instant delivery (push)                          | ✅                            | ⚠️ while the background runs ⁴ | ⚠️ when Firefox is open ²            | ⚠️ when Vivaldi is open ² | ⚠️ when run                   |

✅ supported · ⚠️ partly, or with a catch · ❌ not available

Needs Chrome 147 or later (or a browser based on it), or Firefox 140 or later.

1. Chrome can't backdate visits: history from other devices shows as visited
   when it synced. The real times are kept and reach Firefox correctly.
2. Android pauses the browser in the background, so a tab or file sent to the
   phone arrives when the browser is next open.
3. Firefox's file picker closes the popup, so the popup's **Shared** tab opens
   the settings page instead.
4. Firefox can stop an idle extension background, which closes its push
   connection; the five-minute background sync then catches up.
5. The Chrome build, on Chromium browsers for Android that run extensions.
   Tested on Vivaldi for Android (8.2 and later), which installs it from the
   Chrome Web Store, and on Brave Beta for Android (1.102), where the extension
   is loaded unpacked after turning on "Brave extension support" in
   `brave://flags`. What was tested is in
   [mobile browser tests](docs/mobile-browser-tests.md).

## Repository

| Path                           | What                                                                                                                                                                                                                   |
| ------------------------------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `crates/ubs-crypto`            | Key derivation, record encryption, device pairing (pure Rust)                                                                                                                                                          |
| `crates/ubs-wasm`              | The same crypto compiled to WebAssembly for the extension                                                                                                                                                              |
| `crates/ubs-proto`             | Wire types shared by server and clients                                                                                                                                                                                |
| `crates/ubs-server`            | The sync server (axum + SQLite)                                                                                                                                                                                        |
| `crates/ubs-store-proto`       | The storage protocol: what a backend holds, and how a server reaches one in another process                                                                                                                            |
| `crates/ubs-store-conformance` | Black-box tests any storage service must pass                                                                                                                                                                          |
| `crates/ubs-cli`               | Rust client library and the `ubs` command-line client                                                                                                                                                                  |
| `extension/`                   | The browser extension (WXT, TypeScript, Manifest V3)                                                                                                                                                                   |
| `deploy/`                      | Dockerfile and Unraid template for self-hosting (`docker-compose.yml` is at the repo root)                                                                                                                             |
| `docs/`                        | [Architecture](docs/architecture.md), [self-hosting](docs/self-hosting.md), [protocol](docs/protocol.md), [cryptography](docs/crypto.md), [security audit](docs/security-audit.md), [performance](docs/performance.md), [mobile browser tests](docs/mobile-browser-tests.md) |

## Using it

1. Run a server (see [self-hosting](docs/self-hosting.md)), or use a hosted one.
2. Install the extension, open its settings, and create an account. The
   passphrase needs 12 or more characters and must not contain your login or
   the server's name; four or more unrelated words work well. Save the
   **recovery key** it shows: it is the only way back in if you forget the
   passphrase.
3. On your other browsers, either sign in with the passphrase or choose
   **Pair with a device** and scan (or type) the code that a signed-in browser
   shows with **Pair a new device**, under **Devices** in its settings.

Each device can switch open tabs, history and bookmarks off in its settings:

- **Open tabs**: each device publishes its tabs. Private windows are never
  included, nor are the windows of installed web apps. While only those are
  open, your other devices keep seeing the last tabs. Switching it off removes
  this device's tabs from the server.
- **History**: the last 90 days; on Firefox, as far back as the server keeps
  records (90 days unless it allows more). Deleting specific pages propagates;
  "clear all history" stays local on purpose. Switching it off forgets this
  device's sync state; switching it back on queues local history again.
- **Bookmarks**: full two-way sync. Firefox's Bookmarks Menu appears in Chrome
  as a "Bookmarks Menu" folder under Other bookmarks. Some Chromium browsers
  hide a top-level folder while it is empty (the bookmarks bar on Android,
  Mobile bookmarks on desktop); its bookmarks then appear in a folder of that
  name, and move into the real one once the browser shows it. Bookmarks that
  Chrome keeps in your Google Account are left for Google to sync; only the ones
  on the device are synced here, and if the browser offers no folder on the
  device, bookmark sync reports that instead. A new device's bookmarks are
  matched with those in your account instead of copied, taking the account's
  titles, folders and order. Switching it off forgets this device's sync state.
  Switching it back on matches the same way, including bookmarks renamed or moved
  elsewhere meanwhile; bookmarks deleted elsewhere meanwhile come back.

The popup and the settings page have view-only **Open tabs**, **History** and
**Bookmarks** tabs. They show what is in your account, fetched when you open
them, even in a browser that doesn't sync that collection: Open tabs lists your
other devices' tabs whether or not this one shares its own. History loads
newest first as you scroll. What they show is kept in memory only, forgotten
on lock or restart; opening History or Bookmarks again fetches only what
changed since. If the server can't be reached, they show the last copy.

**Sending files** works to devices that turned on **Receive files on this
device** in their settings. Files are encrypted on the sending device, at most
1 GiB each by default; the server can allow up to 2 GiB, or less. They wait on the
server for up to 7 days, until the receiving browser is next online, and count
against the account's storage until then.

**Shared** lists the tabs and files this browser sent and received (not your
browsing history), in memory until the browser closes; files waiting to be
saved stay listed until saved or discarded. The receiving device
sends back an encrypted receipt, so a sent item shows when it was opened,
saved or refused. A file the other device hasn't fetched yet can be
cancelled, which deletes it from the server.

### Known limitations

- **Bookmarklets** (`javascript:` bookmarks) stay on the device they were made
  on: syncing them would let one compromised device run code in the pages of
  all the others.
- **Bookmark separators** exist only in Firefox. Chrome keeps their place so
  it never deletes them, but does not show them.
- Bookmarks with `file:`, `place:` or `about:` URLs are not synced.
- Tombstones of deleted bookmarks are kept for 90 days. A device offline for
  longer re-reads all bookmarks when it returns and drops the ones that are
  gone, except those it edited while away, which it keeps.
- Received files go to the Downloads folder only. Where the extension can't
  save them (Firefox for Android), or a download fails, they wait under
  **Shared** for the user to save.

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
npx puppeteer browsers install firefox
npm run test:e2e          # real Chromium and Firefox against the server and the Rust CLI
npm run api:check         # fails if the TypeScript API types are stale
npm run build             # .output/chrome-mv3 and .output/firefox-mv3
```

The property and model tests run a small number of random cases by default. To search harder
(a failure prints its seed, which replays it):

```sh
# Server: hostile bodies, and models of usage, commands, records, files, devices and passphrases
UBS_FUZZ_CASES=2000 cargo test --release -p ubs-server --test api
UBS_FUZZ_SEED=<seed> cargo test --release -p ubs-server --test api <scenario>
UBS_TEST_STORE=remote cargo test --release -p ubs-server --test api   # through a remote store
PROPTEST_CASES=20000 cargo test --release -p ubs-proto -p ubs-store-proto -p ubs-crypto

# Extension: history, bookmarks, tabs, send tab, files, share history and the parsers
cd extension
UBS_PROPERTY_RUNS=1000 npx vitest run tests/*.property.test.ts
UBS_PROPERTY_SEED=<seed> UBS_PROPERTY_PATH=<path> npx vitest run tests/<file>.property.test.ts
```

The `ubs` CLI (`cargo run -p ubs-cli -- --help`) is a second client used by the
end-to-end tests; it is handy for poking at a server too.

Coverage and performance:

```sh
# Line coverage (CI requires 90% outside the CLI entry points)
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

## Publishing

```sh
cd extension
npm run zip                 # .output/*-chrome.zip, *-firefox.zip and *-sources.zip (for Firefox's review)
npm run zip:sideload        # .output/*-chrome.zip with the pinned extension ID (`key`), for unpacked installs; the store build has none
npm run store:screenshots   # store/screenshots/, from the real extension with sample data
```

Bump `version` in `extension/package.json` before each upload (WXT copies it into the manifest).
Listing text, permission justifications and privacy answers are in [store/listing.md](store/listing.md); the
privacy policy is [PRIVACY.md](PRIVACY.md).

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
