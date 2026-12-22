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

/**
 * Whether this is Firefox for Android, whose `downloads` API hangs instead of settling and whose
 * `idle` observer wakes suspended event pages in a loop.
 */
export async function isFirefoxAndroid(): Promise<boolean> {
  if (!(await isAndroid())) return false;
  return import.meta.env.BROWSER === 'firefox' || 'getBrowserInfo' in browser.runtime;
}
