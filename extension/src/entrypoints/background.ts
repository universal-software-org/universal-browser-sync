import { browser } from 'wxt/browser';

import { type BrowserName } from '@/background/account';
import { Controller } from '@/background/controller';
import { listenForHandovers } from '@/lib/file-handover';
import { listen } from '@/lib/messages';

export default defineBackground(() => {
  const browserName: BrowserName =
    import.meta.env.BROWSER === 'firefox' ? 'firefox' : import.meta.env.BROWSER === 'chrome' ? 'chrome' : 'other';
  const controller = new Controller(browserName);
  listen(controller.handlers());
  listenForHandovers({
    announce: (announced) => controller.announceFiles(announced),
    handOver: (ids, reason) => controller.handOverFiles(ids, reason),
  });
  controller.start();

  browser.runtime.onInstalled.addListener(({ reason }) => {
    if (reason === 'install') void browser.runtime.openOptionsPage();
  });
});
