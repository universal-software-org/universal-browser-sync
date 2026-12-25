import { resolve } from 'node:path';
import { defineConfig } from 'wxt';

export default defineConfig({
  srcDir: 'src',
  // Firefox reviewers rebuild from the sources zip, and the WebAssembly comes from the
  // Rust workspace beside this folder: zip from the repository root, so the zip holds
  // `crates/`, the workspace manifest and lock file, and `extension/`. Built output is
  // left out, so what is reviewed is what gets built.
  zip: {
    sourcesRoot: resolve(import.meta.dirname, '..'),
    includeSources: ['Cargo.toml', 'Cargo.lock', 'LICENSE*', 'NOTICE', 'crates/**', 'extension/**'],
    excludeSources: [
      '**/target/**',
      'extension/src/wasm/**',
      'extension/public/ubs_wasm_bg.wasm',
      'extension/test-results/**',
      'extension/playwright-report/**',
    ],
  },
  // The pages are Preact components; Vite's Oxc transform compiles their JSX.
  vite: () => ({ oxc: { jsx: { runtime: 'automatic', importSource: 'preact' } } }),
  manifest: ({ mode, browser }) => ({
    name: 'Universal Browser Sync',
    // UBS_SIDELOAD=1 pins the Chrome extension ID for sideloaded builds, so the ID stays
    // the same across rebuilds and machines. This is the public half of a key pair; the
    // private half is only needed to pack a .crx with the same ID. The Chrome Web Store
    // refuses a manifest with a `key`, so the store package is built without it. Firefox
    // pins its ID with `browser_specific_settings.gecko.id` below.
    ...(browser === 'firefox' || !process.env.UBS_SIDELOAD
      ? {}
      : {
          key: 'MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAx8MRlhTCI8/faLtSEi+hbpMyEBOWqH6NIxYT2CKLz13PjwcfjRHd6q/B86szsi+MBh2Z7oypsQPFKqxp5SJ/PjmNA17Auf1htBV22iXx0r2YV2gXi8Foq9Nd+ChGI11MeEeDdsi60NEwnUXIM7bLoHtlyEoxZyXnYCH9vNj2eoFDJ8DMRHLTBT9CgrAs7oS59vjitaJpanBxo9EPIps2mdw8di64iF9nhToTTJQQ9+WaSTmu/Xw7jamJjLpXRVRxxqiL/9N4kGvedi2HCRAtLxql7bnmPjDjfEMrT51CNYsVObi8Q18z6oAGDLRIbQq68XowoywUGUhHqBiKuK9kbwIDAQAB',
        }),
    description: 'End-to-end encrypted sync of tabs, history and bookmarks across Firefox and Chrome.',
    // Pages and the offscreen document get their answers as promises returned from
    // `runtime.onMessage` listeners, which Chrome ignores before 147.
    minimum_chrome_version: '147',
    // History, bookmarks and downloads are requested when the user turns that collection
    // (or receiving files) on, so the install prompt only mentions tabs. Development and
    // e2e builds list them as required, since headless browsers cannot click a prompt.
    // Chrome saves received files through an offscreen document (`background/downloads.ts`).
    permissions: [
      'tabs',
      'storage',
      'alarms',
      'idle',
      'contextMenus',
      'notifications',
      ...(browser === 'firefox' ? [] : ['offscreen']),
      ...(mode === 'production' ? [] : ['bookmarks', 'history', 'downloads']),
    ],
    optional_permissions: mode === 'production' ? ['bookmarks', 'history', 'downloads'] : [],
    // Development and e2e builds talk to a local server without a permission
    // prompt (headless browsers cannot click it). Release builds request the
    // chosen server's origin at runtime from the options page.
    host_permissions: mode === 'production' ? [] : ['http://localhost/*', 'http://127.0.0.1/*'],
    // Match patterns cannot express private IP ranges, so plain http is declared
    // broadly here and restricted to local-network addresses in the code
    // (`lib/server-url.ts`). Nothing is granted until the user approves the
    // prompt for one server's origin.
    optional_host_permissions: ['https://*/*', 'http://*/*'],
    content_security_policy: {
      extension_pages: "script-src 'self' 'wasm-unsafe-eval'; object-src 'self'; img-src 'self' data: blob:",
    },
    browser_specific_settings: {
      gecko: {
        id: 'sync@universal-browser-sync',
        strict_min_version: '140.0',
        // Tabs, history and bookmarks leave the device, end-to-end encrypted, to the sync server.
        // Bookmarks are opt-in, like their permission.
        data_collection_permissions: { required: ['browsingActivity'], optional: ['bookmarksInfo'] },
      },
      // Firefox for Android: tabs and send-tab only, as it has no history or bookmarks API.
      gecko_android: { strict_min_version: '140.0' },
    },
  }),
});
