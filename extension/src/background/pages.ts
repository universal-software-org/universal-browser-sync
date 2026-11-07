// Opening the extension's own pages.
import { browser } from 'wxt/browser';

/** Shows the settings page's Shared tab, where received files are saved when the extension can't save them. */
export async function showSharedPage(): Promise<void> {
  const page = browser.runtime.getURL('/options.html');
  const url = `${page}#shared`;
  // Compared by hand: not every browser takes its own extension's URLs as query patterns.
  const open = (await browser.tabs.query({})).find((t) => t.url?.startsWith(page));
  if (open?.id !== undefined) await browser.tabs.update(open.id, { url, active: true });
  else await browser.tabs.create({ url, active: true });
}
