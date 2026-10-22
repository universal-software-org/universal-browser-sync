import '@/lib/ui.css';
import { browser } from 'wxt/browser';

import { isSyncableUrl } from '@/collections/tabs';
import { busy, h, render, timeAgo } from '@/lib/dom';
import { type SignedInStatus, send } from '@/lib/messages';

const root = document.querySelector<HTMLElement>('#app')!;

async function refresh(): Promise<void> {
  const status = await send('getStatus', {});
  if (status.state === 'signedOut') return renderSignedOut();
  if (status.state === 'locked') return renderLocked(status);
  return renderUnlocked(status);
}

function renderSignedOut(): void {
  render(
    root,
    h('h1', { textContent: 'Universal Browser Sync' }),
    h('p', { className: 'muted', textContent: 'Sync tabs, history and bookmarks, end-to-end encrypted.' }),
    h('button', {
      className: 'primary',
      textContent: 'Sign in or create account',
      onclick: () => void browser.runtime.openOptionsPage().then(() => window.close()),
    }),
  );
}

function renderLocked(status: SignedInStatus): void {
  const passphrase = h('input', { type: 'password', autocomplete: 'current-password', required: true, autofocus: true });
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
  render(root, h('h1', { textContent: 'Sync is locked' }), h('p', { className: 'muted', textContent: status.login }), form);
}

async function renderUnlocked(status: SignedInStatus): Promise<void> {
  const syncLine = h('span', { className: 'muted' });
  const showLastSync = (s: typeof status.lastSync) => {
    syncLine.textContent = !s?.at ? 'Not synced yet' : s.error ? `Sync failed: ${s.error}` : `Synced ${timeAgo(s.at)}`;
    syncLine.className = s?.error ? 'error' : 'muted';
  };
  showLastSync(status.lastSync);

  const syncButton = h('button', { textContent: 'Sync now' });
  syncButton.onclick = async () => {
    syncButton.disabled = true;
    showLastSync(await send('syncNow', {}).finally(() => (syncButton.disabled = false)));
    await renderTabs(tabsSection);
  };
  const lockButton = h('button', {
    textContent: 'Lock',
    onclick: () => void send('lock', {}).then(refresh),
  });
  const tabsSection = h('div', {});
  const sendSection = h('div', {});

  render(
    root,
    h('div', { className: 'row' }, h('h1', { textContent: 'Universal Browser Sync' }), lockButton),
    h('div', { className: 'row' }, syncLine, syncButton),
    sendSection,
    h('h2', { textContent: 'Tabs on other devices' }),
    tabsSection,
  );
  await Promise.all([renderSendTab(sendSection), renderTabs(tabsSection)]);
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
        await send('sendTab', { deviceId: d.id, url, title });
        button.textContent = `Sent to ${d.name}`;
      } catch (err) {
        error.textContent = err instanceof Error ? err.message : String(err);
        button.disabled = false;
      }
    };
    return button;
  });
  render(section, h('h2', { textContent: 'Send this tab to' }), h('div', { className: 'send' }, ...buttons), error);
}

async function renderTabs(section: HTMLElement): Promise<void> {
  const devices = await send('getRemoteTabs', {});
  if (devices.length === 0) {
    render(section, h('p', { className: 'muted', textContent: 'No other devices have synced tabs yet.' }));
    return;
  }
  render(
    section,
    ...devices.flatMap((d) => [
      h('h3', { textContent: `${d.deviceName} · ${timeAgo(d.updated)}` }),
      h(
        'ul',
        { className: 'tabs' },
        ...d.windows.flat().map((t) =>
          h(
            'li',
            {},
            h(
              'a',
              {
                href: t.url,
                title: t.url,
                onclick: (e: MouseEvent) => {
                  e.preventDefault();
                  // Re-checked here: only plain web pages are opened.
                  if (isSyncableUrl(t.url)) void browser.tabs.create({ url: t.url });
                },
              },
              t.favIconUrl ? h('img', { src: t.favIconUrl, alt: '', referrerPolicy: 'no-referrer' }) : null,
              t.title,
            ),
          ),
        ),
      ),
    ]),
  );
}

refresh().catch((err: unknown) => render(root, h('p', { className: 'error', textContent: String(err) })));
