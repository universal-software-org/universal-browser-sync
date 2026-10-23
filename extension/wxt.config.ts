import { defineConfig } from 'wxt';

export default defineConfig({
  srcDir: 'src',
  manifest: ({ mode }) => ({
    name: 'Universal Browser Sync',
    description: 'End-to-end encrypted sync of tabs, history and bookmarks across Firefox and Chrome.',
    // WebSocket activity keeps an MV3 service worker alive from Chrome 116.
    minimum_chrome_version: '116',
    // History and bookmarks are requested when the user turns that collection on, so
    // the install prompt only mentions tabs. Development and e2e builds list them as
    // required, since headless browsers cannot click a prompt.
    permissions: [
      'tabs',
      'storage',
      'alarms',
      'idle',
      'contextMenus',
      'notifications',
      ...(mode === 'production' ? [] : ['bookmarks', 'history']),
    ],
    optional_permissions: mode === 'production' ? ['bookmarks', 'history'] : [],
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
      extension_pages: "script-src 'self' 'wasm-unsafe-eval'; object-src 'self'",
    },
    browser_specific_settings: {
      gecko: {
        id: 'sync@universal-browser-sync',
        strict_min_version: '140.0',
        // Tabs, history and bookmarks leave the device, end-to-end encrypted, to the sync server.
        // Bookmarks are opt-in, like their permission.
        data_collection_permissions: { required: ['browsingActivity'], optional: ['bookmarksInfo'] },
      },
    },
  }),
});
