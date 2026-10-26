import { browser } from 'wxt/browser';

/** Whether this browser runs on Android (Firefox for Android), where several extension APIs are missing. */
export async function isAndroid(): Promise<boolean> {
  try {
    return (await browser.runtime.getPlatformInfo()).os === 'android';
  } catch {
    // Unknown platform: treat it as desktop.
    return false;
  }
}
