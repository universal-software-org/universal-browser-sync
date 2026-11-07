// Naming this device from what the browser says about itself.
import { browser } from 'wxt/browser';

type NavigatorExtras = Navigator & {
  userAgentData?: { platform?: string; brands?: { brand: string }[] };
  brave?: { isBrave?: () => Promise<boolean> };
};

/** The Chromium build also runs in Edge, Opera, Vivaldi and Brave, which say so in their user agent or brands. */
function chromiumBrand(nav: NavigatorExtras): string {
  const brands = nav.userAgentData?.brands?.map((b) => b.brand) ?? [];
  if (brands.includes('Microsoft Edge') || /\bEdg\//.test(nav.userAgent)) return 'Edge';
  if (brands.includes('Opera') || /\bOPR\//.test(nav.userAgent)) return 'Opera';
  if (brands.includes('Vivaldi') || /\bVivaldi\//.test(nav.userAgent)) return 'Vivaldi';
  return 'Chrome';
}

export function deviceNameFor(browserName: string): string {
  const platform = (navigator as NavigatorExtras).userAgentData?.platform;
  return platform ? `${browserName} on ${platform}` : browserName;
}

export function defaultDeviceName(): string {
  const nav = navigator as NavigatorExtras;
  return deviceNameFor(import.meta.env.BROWSER === 'firefox' ? 'Firefox' : chromiumBrand(nav));
}

/** Whether the browser tells pages its platform; Firefox doesn't. */
export function hasPlatformHint(): boolean {
  return !!(navigator as NavigatorExtras).userAgentData?.platform;
}

const PLATFORM_NAMES: Record<string, string> = {
  android: 'Android',
  mac: 'macOS',
  win: 'Windows',
  linux: 'Linux',
  cros: 'ChromeOS',
};

export async function platformName(): Promise<string | undefined> {
  try {
    return PLATFORM_NAMES[(await browser.runtime.getPlatformInfo()).os];
  } catch {
    return undefined;
  }
}

/** Brave hides itself from the user agent and brands; only an async call reveals it. */
export async function isBrave(): Promise<boolean> {
  try {
    return (await (navigator as NavigatorExtras).brave?.isBrave?.()) === true;
  } catch {
    return false;
  }
}
