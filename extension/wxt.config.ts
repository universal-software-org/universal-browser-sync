import { defineConfig } from 'wxt';

export default defineConfig({
  srcDir: 'src',
  manifest: ({ mode }) => ({
    name: 'Universal Browser Sync',
    description: 'End-to-end encrypted sync of tabs, history and bookmarks across Firefox and Chrome.',
    // WebSocket activity keeps an MV3 service worker alive from Chrome 116.
    minimum_chrome_version: '116',
    permissions: ['bookmarks', 'history', 'tabs', 'storage', 'alarms', 'idle', 'contextMenus', 'notifications'],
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
        // History and bookmarks leave the device, end-to-end encrypted, to the sync server.
        data_collection_permissions: { required: ['browsingActivity', 'bookmarksInfo'] },
      },
    },
  }),
});
