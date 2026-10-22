import { defineConfig } from 'wxt';

export default defineConfig({
  srcDir: 'src',
  manifest: {
    name: 'Universal Browser Sync',
    description: 'End-to-end encrypted sync of tabs, history and bookmarks across Firefox and Chrome.',
    permissions: ['bookmarks', 'history', 'tabs', 'storage', 'alarms', 'contextMenus', 'notifications'],
    // Self-hosted servers are granted at runtime from the options page.
    optional_host_permissions: ['https://*/*', 'http://localhost/*', 'http://127.0.0.1/*'],
    content_security_policy: {
      extension_pages: "script-src 'self' 'wasm-unsafe-eval'; object-src 'self'",
    },
    browser_specific_settings: {
      gecko: { id: 'sync@universal-browser-sync', strict_min_version: '140.0',
        // History and bookmarks leave the device, end-to-end encrypted, to the sync server.
        data_collection_permissions: { required: ['browsingActivity', 'bookmarksInfo'] },
      },
    },
  },
});
