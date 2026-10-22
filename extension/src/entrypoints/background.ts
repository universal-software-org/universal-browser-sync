import { browser } from 'wxt/browser';

import { AccountManager, type BrowserName } from '@/background/account';
import { Syncer } from '@/background/sync';
import { listen } from '@/lib/messages';
import { remoteTabsItem } from '@/lib/storage';

export default defineBackground(() => {
  const browserName: BrowserName =
    import.meta.env.BROWSER === 'firefox' ? 'firefox' : import.meta.env.BROWSER === 'chrome' ? 'chrome' : 'other';
  const account = new AccountManager(browserName);
  const syncer = new Syncer(account, browserName);

  listen({
    getStatus: () => account.status(),
    signup: async (req) => {
      const recoveryKey = await account.signup(req);
      void syncer.syncAll();
      return { recoveryKey };
    },
    login: async (req) => {
      await account.login(req);
      void syncer.syncAll();
      return {};
    },
    unlock: async ({ passphrase }) => {
      await account.unlock(passphrase);
      void syncer.syncAll();
      return {};
    },
    lock: async () => {
      await account.lock();
      return {};
    },
    logout: async () => {
      await account.logout();
      return {};
    },
    syncNow: () => syncer.syncAll(),
    getRemoteTabs: async () =>
      Object.values(await remoteTabsItem.getValue()).sort((a, b) => b.updated - a.updated),
  });

  syncer.start();
  // Lets the UI open the options page from the toolbar on first install.
  browser.runtime.onInstalled.addListener(({ reason }) => {
    if (reason === 'install') void browser.runtime.openOptionsPage();
  });
});
