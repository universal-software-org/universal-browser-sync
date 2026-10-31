import { browser } from 'wxt/browser';

/** Whether this browser runs on Android, where pages get the mobile layout. */
export async function isAndroid(): Promise<boolean> {
  try {
    return (await browser.runtime.getPlatformInfo()).os === 'android';
  } catch {
    // Unknown platform: treat it as desktop.
    return false;
  }
}
