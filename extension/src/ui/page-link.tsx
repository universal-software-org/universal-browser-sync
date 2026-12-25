// Links to web pages from the extension's own pages, which open in a new tab.
import type { ComponentChildren } from 'preact';
import { browser } from 'wxt/browser';

import { isSyncableUrl } from '@/collections/tabs';

/** This page is the toolbar popup. */
export const inPopup = () => location.pathname.endsWith('/popup.html');

/**
 * Firefox closes the popup when its file picker opens, losing the choice (bug 1292701), so
 * anything that picks files is sent to the settings page instead.
 */
export const pickerClosesPage = () => import.meta.env.BROWSER === 'firefox' && inPopup();

/**
 * Opens `url` in a new tab in front. The popup then closes: on desktop it would close as the tab
 * takes focus anyway, but on Android it stays over the new tab, so the tap seems to do nothing.
 */
export async function openInTab(url: string): Promise<void> {
  await browser.tabs.create({ url, active: true });
  if (inPopup()) window.close();
}

/** A link that opens in a new tab, for plain web pages only. */
export function PageLink(props: { url: string; title: string; detail?: string; icon?: ComponentChildren }) {
  const safe = isSyncableUrl(props.url);
  return (
    <a
      href={safe ? props.url : undefined}
      title={props.url}
      onClick={(e) => {
        e.preventDefault();
        // Re-checked here: only plain web pages are opened.
        if (safe) void openInTab(props.url);
      }}
    >
      {props.icon}
      <span class="page-title">{props.title}</span>
      {props.detail && <span class="muted">{props.detail}</span>}
    </a>
  );
}
