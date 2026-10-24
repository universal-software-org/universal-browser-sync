import { browser } from 'wxt/browser';

import type { OptionalPermission } from '@/lib/optional-permissions';

export const DEFAULT_SERVER = import.meta.env.DEV ? 'http://localhost:8080' : '';
export const MIN_PASSPHRASE = 10;
export const POLL_MS = 1_000;

/**
 * Asks for access to the server's origin, plus `permissions` (history and bookmarks, which
 * replacing local data clears). Needs the click that submitted the form: call it before awaiting
 * anything.
 */
export async function requestServerAccess(
  serverUrl: string,
  permissions: readonly OptionalPermission[] = [],
): Promise<true> {
  const url = new URL(serverUrl);
  // Match patterns ignore the port.
  const origins = [`${url.protocol}//${url.hostname}/*`];
  // No `contains` check first: awaiting anything before `request` makes Firefox
  // drop the user gesture. `request` resolves true at once if already granted.
  if (!(await browser.permissions.request({ origins, permissions: [...permissions] }))) {
    throw new Error(`Permission to contact ${url.host} was denied`);
  }
  return true;
}

type NavigatorExtras = Navigator & {
  userAgentData?: { platform?: string; brands?: { brand: string }[] };
  brave?: { isBrave?: () => Promise<boolean> };
};

/** The Chromium build also runs in Edge, Opera, Vivaldi and Brave, which say so in their user agent or brands. */
function chromiumBrand(nav: NavigatorExtras): string {
  const brands = nav.userAgentData?.brands?.map((b) => b.brand) ?? [];
  if (brands.includes('Microsoft Edge') || /\bEdg\//.test(nav.userAgent)) return 'Edge';
  if (brands.includes('Opera') || /\bOPR\//.test(nav.userAgent)) return 'Opera';
  if (/\bVivaldi\//.test(nav.userAgent)) return 'Vivaldi';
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

export function checkNewPassphrase(passphrase: string, confirmation: string): void {
  if (passphrase.length < MIN_PASSPHRASE) throw new Error(`Use at least ${MIN_PASSPHRASE} characters`);
  if (passphrase !== confirmation) throw new Error('Passphrases do not match');
}

export function formatSas(sas: string): string {
  return `${sas.slice(0, 3)} ${sas.slice(3)}`;
}

export function cameraMessage(err: unknown): string {
  const name = err instanceof DOMException ? err.name : '';
  if (name === 'NotAllowedError') return 'Camera access was denied. Allow it for this page, or type the code.';
  if (name === 'NotFoundError') return 'No camera found. Type the code instead.';
  return `Could not use the camera: ${err instanceof Error ? err.message : String(err)}`;
}

/** The host of `serverUrl`, or '' while it isn't a URL yet. */
export function hostOf(serverUrl: string): string {
  try {
    return new URL(serverUrl).host;
  } catch {
    return '';
  }
}
