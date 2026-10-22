import '@/lib/ui.css';
import { browser } from 'wxt/browser';

import { busy, h, render } from '@/lib/dom';
import { type Credentials, send } from '@/lib/messages';

const root = document.querySelector<HTMLElement>('#app')!;
const DEFAULT_SERVER = import.meta.env.DEV ? 'http://localhost:8080' : '';
const MIN_PASSPHRASE = 10;

async function refresh(): Promise<void> {
  const status = await send('getStatus', {});
  if (status.state === 'signedOut') return renderSignIn();
  const toggles = await renderCollectionToggles();
  render(
    root,
    h('h1', { textContent: 'Universal Browser Sync' }),
    h(
      'div',
      { className: 'stack' },
      h('div', {}, 'Signed in as ', h('strong', { textContent: status.login })),
      h('div', { className: 'muted', textContent: `Server: ${status.serverUrl}` }),
      h('div', { className: 'muted', textContent: `This device: ${status.deviceName}` }),
      h('div', { className: 'muted', textContent: status.state === 'locked' ? 'Locked — unlock from the toolbar button.' : 'Unlocked' }),
      toggles,
      h('button', {
        textContent: 'Sign out of this device',
        onclick: () => {
          if (confirm('Sign out? This device stops syncing and is removed from your account.')) {
            void send('logout', {}).then(refresh);
          }
        },
      }),
    ),
  );
}

const COLLECTION_LABELS = {
  tabs: 'Open tabs',
  history: 'History (last 90 days)',
  bookmarks: 'Bookmarks',
} as const;

async function renderCollectionToggles(): Promise<HTMLElement> {
  let settings = await send('getSettings', {});
  const error = h('div', { className: 'error' });
  const boxes = (Object.keys(COLLECTION_LABELS) as Array<keyof typeof COLLECTION_LABELS>).map((name) => {
    const box = h('input', { type: 'checkbox', checked: settings[name] });
    box.onchange = async () => {
      error.textContent = '';
      try {
        settings = await send('setSettings', { settings: { ...settings, [name]: box.checked } });
      } catch (err) {
        box.checked = !box.checked;
        error.textContent = err instanceof Error ? err.message : String(err);
      }
    };
    return h('label', { className: 'check' }, box, COLLECTION_LABELS[name]);
  });
  return h('fieldset', { className: 'stack' }, h('legend', { textContent: 'Sync on this device' }), ...boxes, error);
}

/** Asks for access to the server's origin; needs the click that submitted the form. */
async function requestServerAccess(serverUrl: string): Promise<void> {
  const url = new URL(serverUrl);
  // Match patterns ignore the port.
  const origins = [`${url.protocol}//${url.hostname}/*`];
  if (await browser.permissions.contains({ origins })) return;
  if (!(await browser.permissions.request({ origins }))) {
    throw new Error(`Permission to contact ${url.host} was denied`);
  }
}

function defaultDeviceName(): string {
  const browserName = import.meta.env.BROWSER === 'firefox' ? 'Firefox' : 'Chrome';
  const platform = (navigator as Navigator & { userAgentData?: { platform?: string } }).userAgentData?.platform;
  return platform ? `${browserName} on ${platform}` : browserName;
}

function renderSignIn(): void {
  let mode: 'login' | 'signup' = 'login';
  const serverUrl = h('input', { type: 'url', value: DEFAULT_SERVER, placeholder: 'https://sync.example.com', required: true });
  const login = h('input', { type: 'text', autocomplete: 'username', required: true });
  const passphrase = h('input', { type: 'password', autocomplete: 'current-password', required: true });
  const confirmField = h('input', { type: 'password', autocomplete: 'new-password' });
  const deviceName = h('input', { type: 'text', value: defaultDeviceName(), required: true, maxLength: 64 });
  const confirmLabel = h('label', {}, 'Confirm passphrase', confirmField);
  const submit = h('button', { className: 'primary', type: 'submit' });
  const toggle = h('button', { type: 'button' });
  const hint = h('p', { className: 'muted' });
  const error = h('div', { className: 'error' });

  const setMode = (m: typeof mode) => {
    mode = m;
    const signup = m === 'signup';
    confirmLabel.hidden = !signup;
    confirmField.required = signup;
    passphrase.autocomplete = signup ? 'new-password' : 'current-password';
    submit.textContent = signup ? 'Create account' : 'Sign in';
    toggle.textContent = signup ? 'I already have an account' : 'Create a new account';
    hint.textContent = signup
      ? `Your passphrase encrypts everything before it leaves this browser. The server never sees it and cannot reset it. Use at least ${MIN_PASSPHRASE} characters.`
      : '';
  };
  toggle.onclick = () => setMode(mode === 'login' ? 'signup' : 'login');

  const form = h(
    'form',
    {},
    h('label', {}, 'Server', serverUrl),
    h('label', {}, 'Login (email or username)', login),
    h('label', {}, 'Passphrase', passphrase),
    confirmLabel,
    h('label', {}, 'Name for this device', deviceName),
    hint,
    h('div', { className: 'row' }, submit, toggle),
    error,
  );
  form.onsubmit = (e) => {
    e.preventDefault();
    // permissions.request must run synchronously inside the click's user gesture.
    const access = requestServerAccess(serverUrl.value);
    void busy(form, error, async () => {
      if (mode === 'signup') {
        if (passphrase.value.length < MIN_PASSPHRASE) throw new Error(`Use at least ${MIN_PASSPHRASE} characters`);
        if (passphrase.value !== confirmField.value) throw new Error('Passphrases do not match');
      }
      await access;
      const creds: Credentials = {
        serverUrl: serverUrl.value,
        login: login.value,
        passphrase: passphrase.value,
        deviceName: deviceName.value.trim(),
      };
      if (mode === 'signup') {
        const { recoveryKey } = await send('signup', creds);
        renderRecoveryKey(recoveryKey);
      } else {
        await send('login', creds);
        await refresh();
      }
    });
  };

  setMode('login');
  render(root, h('h1', { textContent: 'Set up sync' }), form);
}

function renderRecoveryKey(recoveryKey: string): void {
  render(
    root,
    h('h1', { textContent: 'Save your recovery key' }),
    h('p', {
      textContent:
        'If you forget your passphrase, this key is the only way to get your data back. It is shown once. Store it somewhere safe, such as a password manager.',
    }),
    h('div', { className: 'recovery', textContent: recoveryKey }),
    h('div', { className: 'row' },
      h('button', { textContent: 'Copy', onclick: () => void navigator.clipboard.writeText(recoveryKey) }),
      h('button', { className: 'primary', textContent: 'I saved it', onclick: () => void refresh() }),
    ),
  );
}

refresh().catch((err: unknown) => render(root, h('p', { className: 'error', textContent: String(err) })));
