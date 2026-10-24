import '@/lib/ui.css';
import { browser } from 'wxt/browser';

import { isSyncableUrl } from '@/collections/tabs';
import { brandTitle, busy, h, render, timeAgo } from '@/lib/dom';
import { type SignedInStatus, send } from '@/lib/messages';
import { renderViews } from '@/lib/data-views';
import { isInsecureServer } from '@/lib/server-url';

const root = document.querySelector<HTMLElement>('#app')!;

const settingsButton = () =>
  h('button', {
    textContent: 'Settings',
    onclick: () => void browser.runtime.openOptionsPage().then(() => window.close()),
  });

/** The popup reopens on the tab it was left on. */
const VIEW_KEY = 'popupView';
function loadView(): string | null {
  try {
    return localStorage.getItem(VIEW_KEY);
  } catch {
    return null;
  }
}
function saveView(view: string): void {
  try {
    localStorage.setItem(VIEW_KEY, view);
  } catch {
    // Not remembered; the popup opens on Open tabs.
  }
}

async function refresh(): Promise<void> {
  const status = await send('getStatus', {});
  if (status.state === 'signedOut') return renderSignedOut();
  if (status.state === 'locked') return renderLocked(status);
  return renderUnlocked(status);
}

function renderSignedOut(): void {
  render(
    root,
    brandTitle(),
    h('p', { className: 'muted', textContent: 'Sync tabs, history and bookmarks, end-to-end encrypted.' }),
    h('button', {
      className: 'primary',
      textContent: 'Sign in or create account',
      onclick: () => void browser.runtime.openOptionsPage().then(() => window.close()),
    }),
  );
}

function renderLocked(status: SignedInStatus): void {
  const passphrase = h('input', {
    type: 'password',
    autocomplete: 'current-password',
    required: true,
    autofocus: true,
  });
  const error = h('div', { className: 'error' });
  const form = h(
    'form',
    {},
    h('label', {}, 'Passphrase', passphrase),
    h('button', { className: 'primary', type: 'submit', textContent: 'Unlock' }),
    error,
  );
  form.onsubmit = (e) => {
    e.preventDefault();
    void busy(form, error, async () => {
      await send('unlock', { passphrase: passphrase.value });
      await refresh();
    });
  };
  render(
    root,
    h('h1', { textContent: 'Sync is locked' }),
    h('p', { className: 'muted', textContent: status.login }),
    form,
    h('div', { className: 'row' }, settingsButton()),
  );
}

async function renderUnlocked(status: SignedInStatus): Promise<void> {
  const syncLine = h('span', { className: 'muted' });
  const showLastSync = (s: typeof status.lastSync) => {
    syncLine.textContent = s?.error
      ? `Sync failed: ${s.error}`
      : s?.offline
        ? `Offline, will retry${s.at ? ` · synced ${timeAgo(s.at)}` : ''}`
        : !s?.at
          ? 'Not synced yet'
          : `Synced ${timeAgo(s.at)}`;
    syncLine.className = s?.error ? 'error' : 'muted';
  };
  showLastSync(status.lastSync);

  const syncButton = h('button', { className: 'icon-button', textContent: '↻', title: 'Sync now' });
  syncButton.setAttribute('aria-label', 'Sync now');
  syncButton.onclick = async () => {
    syncButton.disabled = true;
    syncButton.classList.add('spinning');
    showLastSync(
      await send('syncNow', {}).finally(() => {
        syncButton.disabled = false;
        syncButton.classList.remove('spinning');
      }),
    );
    await views.refreshOpenTabs();
  };
  const lockButton = h('button', {
    textContent: 'Lock',
    onclick: () => void send('lock', {}).then(refresh),
  });
  const views = renderViews({ unlocked: true, initial: loadView(), onSelect: saveView });
  const sendSection = h('div', {});

  render(
    root,
    h(
      'div',
      { className: 'row popup-header' },
      brandTitle(),
      h('div', { className: 'row' }, settingsButton(), lockButton),
    ),
    h('div', { className: 'sync-line' }, syncLine, syncButton),
    h('div', {
      className: 'error',
      hidden: !isInsecureServer(status.serverUrl),
      textContent: 'Not encrypted in transit: this server uses http://.',
    }),
    sendSection,
    views.element,
  );
  await renderSendTab(sendSection);
}

async function renderSendTab(section: HTMLElement): Promise<void> {
  const [[active], devices] = await Promise.all([
    browser.tabs.query({ active: true, currentWindow: true }),
    send('getDevices', {}),
  ]);
  if (!active?.url || !isSyncableUrl(active.url) || devices.length === 0) {
    render(section);
    return;
  }
  const { url, title = url } = active;
  const error = h('div', { className: 'error' });
  const buttons = devices.map((d) => {
    const button = h('button', { textContent: d.name });
    button.onclick = async () => {
      button.disabled = true;
      error.textContent = '';
      try {
        const { queued } = await send('sendTab', { deviceId: d.id, url, title });
        button.textContent = queued ? `Queued for ${d.name}` : `Sent to ${d.name}`;
        if (queued) error.textContent = 'Offline. It will be sent when the connection returns.';
      } catch (err) {
        error.textContent = err instanceof Error ? err.message : String(err);
        button.disabled = false;
      }
    };
    return button;
  });
  render(section, h('h2', { textContent: 'Send this tab to' }), h('div', { className: 'send' }, ...buttons), error);
}

refresh().catch((err: unknown) => render(root, h('p', { className: 'error', textContent: String(err) })));
