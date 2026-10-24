import '@/lib/ui.css';
import qrcode from 'qrcode-generator';
import { browser } from 'wxt/browser';

import { INSECURE_WARNING, isInsecureServer } from '@/lib/server-url';
import { brandTitle, busy, h, render, timeAgo } from '@/lib/dom';
import { knownServers } from '@/lib/known-servers';
import { renderViews } from '@/lib/data-views';
import { OPTIONAL_PERMISSIONS, type OptionalPermission, availableCollections } from '@/lib/optional-permissions';
import { parsePairingLink } from '@/lib/pairing-link';
import { scanQr } from '@/lib/qr-scan';
import type { Registration, ServerCheck } from '@/background/server';
import { type Credentials, type SignedInStatus, WRONG_LOGIN, send } from '@/lib/messages';

const root = document.querySelector<HTMLElement>('#app')!;
const DEFAULT_SERVER = import.meta.env.DEV ? 'http://localhost:8080' : '';
const MIN_PASSPHRASE = 10;
const POLL_MS = 1_000;

let stopPolling: (() => void) | undefined;
/**
 * History and bookmarks, where this browser can sync them. Known before the first render, since
 * permission prompts must be requested synchronously inside a click.
 */
let optionalCollections: ReadonlySet<OptionalPermission> = new Set(OPTIONAL_PERMISSIONS);

async function refresh(): Promise<void> {
  stopPolling?.();
  optionalCollections = await availableCollections();
  const status = await send('getStatus', {});
  if (status.state === 'signedOut') return renderSignIn();
  return renderSignedIn(status);
}

const message = (err: unknown) => (err instanceof Error ? err.message : String(err));

// ---------------------------------------------------------------- signed in

async function renderSignedIn(status: SignedInStatus): Promise<void> {
  const unlocked = status.state === 'unlocked';
  const devices = unlocked ? await renderDevices() : null;
  // The new device sets its own name once it has synced, so look again shortly after it appears.
  const redrawDevicesSoon = () => {
    for (const ms of [0, 3000, 8000]) setTimeout(() => void devices?.redraw().catch(() => undefined), ms);
  };
  const options = h(
    'div',
    { className: 'stack' },
    h('div', { className: 'muted', textContent: `This device: ${status.deviceName}` }),
    unlocked ? null : h('div', { className: 'muted', textContent: 'Locked — unlock from the toolbar button.' }),
    renderStaySignedIn(status, unlocked),
    await renderCollectionToggles(),
    unlocked ? renderAddDevice(redrawDevicesSoon) : null,
    devices?.element ?? null,
    unlocked ? renderChangePassphrase() : null,
    unlocked ? await renderUsage() : null,
    unlocked ? renderDeleteAccount(status.login) : null,
    h('button', {
      textContent: 'Sign out of this device',
      onclick: () => {
        if (confirm('Sign out? This device stops syncing and is removed from your account.')) {
          void send('logout', {}).then(refresh);
        }
      },
    }),
  );
  render(
    root,
    brandTitle(),
    h(
      'div',
      { className: 'stack' },
      h('div', {}, 'Signed in as ', h('strong', { textContent: status.login })),
      renderServerStatus(status),
      renderViews({
        options,
        unlocked,
        // The open tab lives in the URL hash, not in storage, so it survives re-renders and reloads.
        initial: location.hash.slice(1),
        onSelect: (view) => history.replaceState(null, '', view === 'options' ? location.pathname : `#${view}`),
        syncButton: true,
      }).element,
    ),
  );
}

const COLLECTION_LABELS = {
  tabs: 'Open tabs',
  history: 'History (last 90 days)',
  bookmarks: 'Bookmarks',
} as const;

/** The account's server with its reachability mark. */
function renderServerStatus(status: SignedInStatus): HTMLElement {
  const url = h('input', { type: 'url', value: status.serverUrl, readOnly: true });
  return serverBlock(url).element;
}

function renderStaySignedIn(status: SignedInStatus, unlocked: boolean): HTMLElement {
  const box = h('input', { type: 'checkbox', checked: status.staySignedIn, disabled: !unlocked });
  const error = h('div', { className: 'error' });
  box.onchange = async () => {
    error.textContent = '';
    try {
      await send('setStaySignedIn', { enabled: box.checked });
    } catch (err) {
      box.checked = !box.checked;
      error.textContent = message(err);
    }
  };
  return h(
    'fieldset',
    { className: 'stack' },
    h('legend', { textContent: 'Unlocking' }),
    h('label', { className: 'check' }, box, 'Stay signed in on this device'),
    h('div', {
      className: 'muted',
      textContent:
        'Keeps sync unlocked after the browser restarts or the extension reloads, so you are not asked for your passphrase. Anyone who can use this browser profile can then read your synced data. Use "Lock" to turn it off for now.',
    }),
    error,
  );
}

/** Other devices on the account, each removable. */
async function renderDevices(): Promise<{ element: HTMLElement; redraw: () => Promise<void> }> {
  const section = h('fieldset', { className: 'stack' }, h('legend', { textContent: 'Devices' }));
  const error = h('div', { className: 'error' });
  const draw = async () => {
    const devices = (await send('listDevices', {})).sort((a, b) => a.name.localeCompare(b.name));
    const rows = devices.map((d) => {
      const remove = h('button', { className: 'danger', textContent: 'Remove' });
      remove.onclick = async () => {
        if (!confirm(`Remove ${d.name}? It is signed out and stops syncing.`)) return;
        remove.disabled = true;
        error.textContent = '';
        try {
          await send('removeDevice', { deviceId: d.id });
          await draw();
        } catch (err) {
          error.textContent = message(err);
          remove.disabled = false;
        }
      };
      const rename = h('button', { textContent: 'Rename' });
      rename.onclick = async () => {
        const name = prompt('New name for this device', d.name)?.trim();
        if (!name || name === d.name) return;
        rename.disabled = true;
        error.textContent = '';
        try {
          await send('renameDevice', { deviceId: d.id, name });
          // The page header shows this device's name too.
          if (d.current) await refresh();
          else await draw();
        } catch (err) {
          error.textContent = message(err);
          rename.disabled = false;
        }
      };
      return h(
        'div',
        { className: 'row' },
        h(
          'div',
          {},
          h('div', { textContent: d.current ? `${d.name} (this device)` : d.name }),
          h('div', {
            className: 'muted',
            textContent: `${d.browser ?? 'unknown browser'} · last seen ${timeAgo(d.last_seen)}`,
          }),
        ),
        h('div', { className: 'row' }, rename, d.current ? null : remove),
      );
    });
    section.replaceChildren(h('legend', { textContent: 'Devices' }), ...rows, error);
  };
  try {
    await draw();
  } catch (err) {
    error.textContent = message(err);
    section.append(error);
  }
  return { element: section, redraw: draw };
}

async function renderCollectionToggles(): Promise<HTMLElement> {
  let settings = await send('getSettings', {});
  const error = h('div', { className: 'error' });
  const shown = (Object.keys(COLLECTION_LABELS) as Array<keyof typeof COLLECTION_LABELS>).filter(
    (name) => name === 'tabs' || optionalCollections.has(name),
  );
  const boxes = shown.map((name) => {
    const box = h('input', { type: 'checkbox', checked: settings[name] });
    box.onchange = async () => {
      error.textContent = '';
      const optional = name === 'history' || name === 'bookmarks';
      try {
        // permissions.request must be the first await, inside the click's user gesture.
        if (optional && box.checked && !(await browser.permissions.request({ permissions: [name] }))) {
          throw new Error(`Permission to read and change your ${name} was denied`);
        }
        settings = await send('setSettings', { settings: { ...settings, [name]: box.checked } });
        // Give the permission back when the collection is turned off. Development builds
        // list it as required, so the browser refuses and that is fine.
        if (optional && !box.checked) await browser.permissions.remove({ permissions: [name] }).catch(() => false);
      } catch (err) {
        box.checked = !box.checked;
        error.textContent = message(err);
      }
    };
    const label = h('label', { className: 'check' }, box, COLLECTION_LABELS[name]);
    if (name !== 'history' || import.meta.env.BROWSER === 'firefox') return label;
    // Chromium's history API cannot set a visit time, so imported visits are dated when they arrive.
    return h(
      'div',
      {},
      label,
      h('div', {
        className: 'muted',
        textContent:
          'This browser cannot set past visit dates, so history from other devices shows as visited today. It still helps address-bar suggestions.',
      }),
    );
  });
  const none = !shown.some((name) => settings[name]);
  return h(
    'fieldset',
    { className: 'stack' },
    h('legend', { textContent: 'Sync on this device' }),
    none
      ? h('div', { className: 'muted', textContent: 'Nothing syncs on this device yet. Choose what to sync.' })
      : null,
    ...boxes,
    shown.length < Object.keys(COLLECTION_LABELS).length
      ? h('div', { className: 'muted', textContent: "History and bookmarks can't sync in this browser." })
      : null,
    error,
  );
}

const PAIRING_WARNING =
  "Anyone who scans this can ask to join your account. Don't show it on a call or screen share.";

/** Signed-in device: show a code for a new device, then check the number it shows. */
function renderAddDevice(onAdded: () => void): HTMLElement {
  const section = h('fieldset', { className: 'stack' });
  const legend = () => h('legend', { textContent: 'Add a device' });
  let stopped = true;
  const stop = () => {
    stopped = true;
  };
  const cancelOffer = () => {
    stop();
    void send('offerCancel', {}).catch(() => undefined);
  };

  const showStart = (note = '') => {
    stop();
    const error = h('div', { className: 'error' });
    const start = h('button', { className: 'primary', type: 'button', textContent: 'Show a code for a new device' });
    start.onclick = () => void busy(start, error, async () => showCode(await send('offerStart', {})));
    render(
      section,
      legend(),
      note ? h('p', { textContent: note }) : null,
      h('p', {
        className: 'muted',
        textContent: 'On the new device, choose "Pair with a device" and scan or type the code shown here.',
      }),
      h('div', { className: 'row' }, start),
      error,
    );
  };

  const showCode = ({ code, link, expires }: { code: string; link: string; expires: number }) => {
    const countdown = h('p', { className: 'muted' });
    const status = h('p', { className: 'muted', textContent: 'Waiting for the new device…' });
    const error = h('div', { className: 'error' });
    const cancel = h('button', { type: 'button', textContent: 'Cancel', onclick: () => (cancelOffer(), showStart()) });
    render(
      section,
      legend(),
      h('p', { textContent: 'On the new device, choose "Pair with a device" and scan this code:' }),
      qrFor(link),
      h('p', { className: 'error', textContent: PAIRING_WARNING }),
      h('p', { className: 'muted', textContent: 'Or enter this code there, with this server:' }),
      h('div', { className: 'pairing-code', textContent: code }),
      h('div', { className: 'row' }, copyButton(code), cancel),
      countdown,
      status,
      error,
    );
    stopped = false;
    stopPolling = stop;
    const showTimeLeft = () => {
      if (stopped) return;
      const left = Math.ceil((expires - Date.now()) / 1000);
      if (left <= 0) return expired();
      countdown.textContent = `Code expires in ${Math.floor(left / 60)}:${String(left % 60).padStart(2, '0')}`;
      setTimeout(showTimeLeft, 1000);
    };
    showTimeLeft();
    const tick = async () => {
      if (stopped) return;
      try {
        const progress = await send('offerPoll', {});
        if (stopped) return;
        if (progress.state === 'joined') return showConfirm(progress.deviceName);
        if (progress.state === 'gone' || progress.state === 'none') return expired();
        error.textContent = '';
      } catch (err) {
        error.textContent = message(err);
      }
      setTimeout(() => void tick(), POLL_MS);
    };
    void tick();
  };

  const expired = () => {
    cancelOffer();
    showStart('That code has expired.');
  };

  const showConfirm = (deviceName: string) => {
    const sas = h('input', {
      type: 'text',
      inputMode: 'numeric',
      autocomplete: 'off',
      required: true,
      maxLength: 7,
      placeholder: '123 456',
    });
    const error = h('div', { className: 'error' });
    const approve = h('button', { className: 'primary', type: 'submit', textContent: 'Add device' });
    const cancel = h('button', { type: 'button', textContent: 'Cancel', onclick: () => (cancelOffer(), showStart()) });
    const form = h(
      'form',
      { className: 'stack' },
      h('p', {}, h('strong', { textContent: deviceName }), ' wants to join your account.'),
      h('label', {}, 'Enter the 6-digit number it shows', sas),
      h('div', { className: 'row' }, approve, cancel),
      error,
    );
    form.onsubmit = (e) => {
      e.preventDefault();
      void busy(form, error, async () => {
        const result = await send('offerConfirm', { sas: sas.value });
        if (result.state === 'wrong') {
          sas.value = '';
          throw new Error(`That isn't the number it shows. ${result.left} ${result.left === 1 ? 'try' : 'tries'} left.`);
        }
        stop();
        if (result.state === 'cancelled') return showStart('Too many wrong numbers, so the pairing was cancelled.');
        render(section, legend(), h('p', { textContent: `Added ${result.deviceName}.` }));
        onAdded();
      });
    };
    stop();
    render(section, legend(), form);
    sas.focus();
  };

  showStart();
  return section;
}

function cameraMessage(err: unknown): string {
  const name = err instanceof DOMException ? err.name : '';
  if (name === 'NotAllowedError') return 'Camera access was denied. Allow it for this page, or type the code.';
  if (name === 'NotFoundError') return 'No camera found. Type the code instead.';
  return `Could not use the camera: ${message(err)}`;
}

function renderChangePassphrase(): HTMLElement {
  const current = h('input', { type: 'password', autocomplete: 'current-password', required: true });
  const next = h('input', { type: 'password', autocomplete: 'new-password', required: true });
  const confirmNext = h('input', { type: 'password', autocomplete: 'new-password', required: true });
  const signOutOthers = h('input', { type: 'checkbox', checked: true });
  const error = h('div', { className: 'error' });
  const done = h('div', { className: 'muted' });
  const form = h(
    'form',
    {},
    h('label', {}, 'Current passphrase', current),
    h('label', {}, 'New passphrase', next),
    h('label', {}, 'Confirm new passphrase', confirmNext),
    h('label', {}, signOutOthers, ' Sign out all other devices (recommended if one may have been lost or compromised)'),
    h('button', { type: 'submit', textContent: 'Change passphrase' }),
    error,
    done,
  );
  form.onsubmit = (e) => {
    e.preventDefault();
    done.textContent = '';
    void busy(form, error, async () => {
      checkNewPassphrase(next.value, confirmNext.value);
      const revoke = signOutOthers.checked;
      await send('changePassphrase', { current: current.value, next: next.value, signOutOthers: revoke });
      form.reset();
      signOutOthers.checked = true;
      done.textContent = revoke
        ? 'Passphrase changed. Other devices are signed out.'
        : 'Passphrase changed. Your other devices pick it up on their next sync.';
    });
  };
  return h('details', {}, h('summary', { textContent: 'Change passphrase' }), form);
}

async function renderUsage(): Promise<HTMLElement | null> {
  try {
    const { usedBytes, quotaBytes } = await send('getUsage', {});
    const mib = (b: number) => (b / 1024 / 1024).toFixed(1);
    return h('div', { className: 'muted', textContent: `Storage: ${mib(usedBytes)} of ${mib(quotaBytes)} MiB used` });
  } catch {
    return null; // offline: not worth an error here
  }
}

function renderDeleteAccount(login: string): HTMLElement {
  const confirmLogin = h('input', { type: 'text', autocomplete: 'off', placeholder: login });
  const passphrase = h('input', { type: 'password', autocomplete: 'current-password', required: true });
  const error = h('div', { className: 'error' });
  const form = h(
    'form',
    {},
    h('p', {
      textContent:
        'Deletes your account and everything synced from the server, and signs out every device. Data on your devices stays. This cannot be undone.',
    }),
    h('label', {}, 'Type your login to confirm', confirmLogin),
    h('label', {}, 'Passphrase', passphrase),
    h('button', { type: 'submit', className: 'danger', textContent: 'Delete account' }),
    error,
  );
  form.onsubmit = (e) => {
    e.preventDefault();
    void busy(form, error, async () => {
      await send('deleteAccount', { confirmLogin: confirmLogin.value, passphrase: passphrase.value });
      await refresh();
    });
  };
  return h('details', {}, h('summary', { textContent: 'Delete account' }), form);
}

// ---------------------------------------------------------------- signed out

/**
 * Asks for access to the server's origin, plus history and bookmarks when `wipes` (replacing local
 * data clears them), where this browser has them. Needs the click that submitted the form.
 */
async function requestServerAccess(serverUrl: string, wipes = false): Promise<true> {
  const url = new URL(serverUrl);
  const permissions = wipes ? [...optionalCollections] : [];
  // Match patterns ignore the port.
  const origins = [`${url.protocol}//${url.hostname}/*`];
  // No `contains` check first: awaiting anything before `request` makes Firefox
  // drop the user gesture. `request` resolves true at once if already granted.
  if (!(await browser.permissions.request({ origins, permissions }))) {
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

function deviceNameFor(browserName: string): string {
  const platform = (navigator as NavigatorExtras).userAgentData?.platform;
  return platform ? `${browserName} on ${platform}` : browserName;
}

function defaultDeviceName(): string {
  const nav = navigator as NavigatorExtras;
  return deviceNameFor(import.meta.env.BROWSER === 'firefox' ? 'Firefox' : chromiumBrand(nav));
}

const PLATFORM_NAMES: Record<string, string> = {
  android: 'Android',
  mac: 'macOS',
  win: 'Windows',
  linux: 'Linux',
  cros: 'ChromeOS',
};

async function platformName(): Promise<string | undefined> {
  try {
    return PLATFORM_NAMES[(await browser.runtime.getPlatformInfo()).os];
  } catch {
    return undefined;
  }
}

/** Brave hides itself from the user agent and brands; only an async call reveals it. */
async function isBrave(): Promise<boolean> {
  try {
    return (await (navigator as NavigatorExtras).brave?.isBrave?.()) === true;
  } catch {
    return false;
  }
}

function checkNewPassphrase(passphrase: string, confirmation: string): void {
  if (passphrase.length < MIN_PASSPHRASE) throw new Error(`Use at least ${MIN_PASSPHRASE} characters`);
  if (passphrase !== confirmation) throw new Error('Passphrases do not match');
}

/** One shared list of servers signed in to before, offered by every server field on the page. */
function knownServersList(): HTMLDataListElement {
  let list = document.getElementById('known-servers') as HTMLDataListElement | null;
  if (!list) {
    list = h('datalist', { id: 'known-servers' });
    document.body.append(list);
  }
  return list;
}

const REPLACE_WARNING =
  'Deletes all bookmarks and history in this browser. Once you turn on bookmark and history sync, only what is in your account will be here. If this browser also syncs with Google, Microsoft or Firefox, those deletions can sync there too.';

/** "Replace all data on this device": a checkbox with its warning, for existing accounts only. */
function replaceLocalField() {
  const checkbox = h('input', { type: 'checkbox' });
  const label = h('label', { className: 'check' }, checkbox, ' Replace all data on this device');
  const note = h('p', { className: 'muted', textContent: REPLACE_WARNING });
  // Nothing to replace in a browser that can't sync history or bookmarks.
  const element = h('div', { hidden: optionalCollections.size === 0 }, label, note);
  // Asked at submit time, so it can still be unticked after reading the warning.
  const confirmed = () => !checkbox.checked || confirm(`${REPLACE_WARNING}\n\nContinue?`);
  return { element, checkbox, confirmed };
}

function serverField() {
  const input = h('input', {
    type: 'url',
    value: DEFAULT_SERVER,
    placeholder: 'https://sync.example.com',
    required: true,
    autocomplete: 'on',
  });
  input.setAttribute('list', 'known-servers');
  const list = knownServersList();
  void knownServers().then((servers) => {
    list.replaceChildren(...servers.map((value) => h('option', { value })));
    // The most recent server fills an empty field, so a returning user can just continue.
    if (!input.value && servers[0]) input.value = servers[0];
  });
  return input;
}

interface ServerBlock {
  element: HTMLElement;
}

/**
 * The server address with a reachability mark and a Check button. `onCheck`
 * hears each result, or `undefined` while there is none.
 */
function serverBlock(serverUrl: HTMLInputElement, onCheck?: (check: ServerCheck | undefined) => void): ServerBlock {
  const mark = h('span', { className: 'status', textContent: '○', title: 'Not checked yet' });
  const note = h('div', { className: 'muted' });
  const insecure = h('div', { className: 'error', hidden: true, textContent: INSECURE_WARNING });
  const checkButton = h('button', { type: 'button', textContent: 'Check' });
  const text = (err: unknown) => (err instanceof Error ? err.message : String(err));

  const show = (state: 'unknown' | 'checking' | 'ok' | 'bad', detail: string) => {
    mark.textContent = { unknown: '○', checking: '…', ok: '✓', bad: '✕' }[state];
    mark.className = `status ${state === 'ok' ? 'ok' : state === 'bad' ? 'bad' : ''}`;
    mark.title = detail;
    note.textContent = detail;
  };

  let latest = 0;
  const check = async (): Promise<void> => {
    const mine = ++latest;
    onCheck?.(undefined);
    if (!serverUrl.value.trim()) return show('unknown', '');
    show('checking', 'Checking…');
    try {
      const reply = await send('checkServer', { serverUrl: serverUrl.value });
      if (mine !== latest) return; // a newer check replaced this one
      show(reply.state === 'ok' ? 'ok' : reply.state === 'error' ? 'bad' : 'unknown', reply.message);
      onCheck?.(reply);
    } catch (err) {
      if (mine === latest) show('bad', text(err));
    }
  };

  // The click is the user gesture the permission prompt needs, so ask before awaiting anything.
  checkButton.onclick = () => {
    const access = requestServerAccess(serverUrl.value).catch((err: unknown) => {
      show('bad', text(err));
      return false;
    });
    void access.then((granted) => (granted ? check() : undefined));
  };
  const warn = () => {
    insecure.hidden = !isInsecureServer(serverUrl.value);
  };
  warn();
  serverUrl.addEventListener('input', warn);
  serverUrl.addEventListener('change', () => void check());
  void check(); // silent: reports "press Check" if the browser has not granted access yet

  const element = h(
    'div',
    { className: 'stack' },
    h('label', {}, 'Server', h('div', { className: 'server-row' }, serverUrl, mark, checkButton)),
    note,
    insecure,
  );
  return { element };
}

function deviceNameField() {
  const guess = defaultDeviceName();
  const input = h('input', { type: 'text', value: guess, required: true, maxLength: 64 });
  // Only replace the guess if the user hasn't typed over it in the meantime.
  if (import.meta.env.BROWSER !== 'firefox' && guess.startsWith('Chrome')) {
    void isBrave().then((brave) => {
      if (brave && input.value === guess) input.value = deviceNameFor('Brave');
    });
  }
  // Firefox has no userAgentData, so the platform comes from the extension API instead.
  if (!(navigator as NavigatorExtras).userAgentData?.platform) {
    void platformName().then((platform) => {
      if (platform && input.value === guess) input.value = `${guess} on ${platform}`;
    });
  }
  return input;
}

function otherWays(current: 'password' | 'pair' | 'recover'): HTMLElement {
  const links = [
    current !== 'password' &&
      h('button', { type: 'button', textContent: 'Sign in with passphrase', onclick: renderSignIn }),
    current !== 'pair' && h('button', { type: 'button', textContent: 'Pair with a device', onclick: renderPairNew }),
    current !== 'recover' && h('button', { type: 'button', textContent: 'Use recovery key', onclick: renderRecover }),
  ];
  return h('div', { className: 'row other-ways' }, ...links);
}

function renderSignIn(): void {
  stopPolling?.();
  let mode: 'login' | 'signup' = 'login';
  // How the server says sign-up works; until it says, the invite field is optional.
  let registration: Registration | undefined;
  const serverUrl = serverField();
  const login = h('input', { type: 'text', autocomplete: 'username', required: true });
  const passphrase = h('input', { type: 'password', autocomplete: 'current-password', required: true });
  const confirmField = h('input', { type: 'password', autocomplete: 'new-password' });
  const deviceName = deviceNameField();
  const replace = replaceLocalField();
  const confirmLabel = h('label', {}, 'Confirm passphrase', confirmField);
  const invite = h('input', { type: 'text', autocomplete: 'off', spellcheck: false });
  const inviteText = h('span', { textContent: 'Invite code (if required)' });
  const inviteLabel = h('label', {}, inviteText, invite);
  const closed = h('p', {
    className: 'error',
    textContent: "This server isn't accepting new accounts. Sign in instead, or ask whoever runs it.",
  });
  const submit = h('button', { className: 'primary', type: 'submit' });
  const hint = h('p', { className: 'muted' });
  const error = h('div', { className: 'error' });
  const signInTab = h('button', { type: 'button', className: 'mode-tab', textContent: 'Sign in' });
  const signUpTab = h('button', { type: 'button', className: 'mode-tab', textContent: 'Create account' });
  const tabs = h('div', { className: 'mode-tabs' }, signInTab, signUpTab);
  tabs.setAttribute('role', 'tablist');
  // Shown after a failed sign-in. It says nothing about whether the login exists.
  const createLink = h('button', { type: 'button', className: 'link', textContent: 'Create an account' });
  const newHere = h('p', { className: 'muted' }, 'New here? ', createLink);
  newHere.hidden = true;

  const setMode = (m: typeof mode) => {
    mode = m;
    const signup = m === 'signup';
    confirmLabel.hidden = !signup;
    confirmField.required = signup;
    passphrase.autocomplete = signup ? 'new-password' : 'current-password';
    submit.textContent = signup ? 'Create account' : 'Sign in';
    for (const [tab, selected] of [
      [signInTab, !signup],
      [signUpTab, signup],
    ] as const) {
      tab.setAttribute('role', 'tab');
      tab.setAttribute('aria-selected', String(selected));
      tab.classList.toggle('active', selected);
    }
    newHere.hidden = true;
    replace.element.hidden = signup;
    hint.textContent = signup
      ? `Your passphrase encrypts everything before it leaves this browser. The server never sees it and cannot reset it. Use at least ${MIN_PASSPHRASE} characters.`
      : '';
    showRegistration();
  };
  // Ask for an invite only where one is needed, and say up front when sign-up is closed.
  function showRegistration(): void {
    const signup = mode === 'signup';
    inviteLabel.hidden = !signup || registration === 'open' || registration === 'closed';
    invite.required = signup && registration === 'invite';
    inviteText.textContent = registration === 'invite' ? 'Invite code' : 'Invite code (if required)';
    closed.hidden = !(signup && registration === 'closed');
    submit.disabled = signup && registration === 'closed';
  }
  signInTab.onclick = () => setMode('login');
  signUpTab.onclick = () => setMode('signup');
  createLink.onclick = () => setMode('signup');

  // Created last: its first check reports back straight away, into the fields above.
  const server = serverBlock(serverUrl, (check) => {
    registration = check?.registration;
    showRegistration();
  });
  const form = h(
    'form',
    {},
    tabs,
    server.element,
    h('label', {}, 'Login (email or username)', login),
    h('label', {}, 'Passphrase', passphrase),
    confirmLabel,
    inviteLabel,
    closed,
    h('label', {}, 'Name for this device', deviceName),
    replace.element,
    hint,
    h('div', { className: 'row' }, submit),
    error,
    newHere,
  );
  form.onsubmit = (e) => {
    e.preventDefault();
    newHere.hidden = true;
    if (mode === 'login' && !replace.confirmed()) return;
    // permissions.request must run synchronously inside the click's user gesture.
    // Replacing local data clears bookmarks and history, which needs those permissions too.
    const wipes = mode === 'login' && replace.checkbox.checked;
    const access = requestServerAccess(serverUrl.value, wipes);
    void busy(form, error, async () => {
      if (mode === 'signup') checkNewPassphrase(passphrase.value, confirmField.value);
      await access;
      const creds: Credentials = {
        serverUrl: serverUrl.value,
        login: login.value,
        passphrase: passphrase.value,
        deviceName: deviceName.value.trim(),
        invite: invite.value,
        replaceLocal: mode === 'login' && replace.checkbox.checked,
      };
      if (mode === 'signup') {
        const { recoveryKey } = await send('signup', creds);
        renderRecoveryKey(recoveryKey);
      } else {
        try {
          await send('login', creds);
        } catch (err) {
          newHere.hidden = !(err instanceof Error && err.message === WRONG_LOGIN);
          throw err;
        }
        await refresh();
      }
    });
  };

  setMode('login');
  render(root, h('h1', { textContent: 'Set up sync' }), form, otherWays('password'));
}

/** A Copy button that reacts: "Copied ✓" for a moment, or says so when the browser refuses. */
function copyButton(text: string): HTMLButtonElement {
  const copy = h('button', { type: 'button', textContent: 'Copy' });
  copy.setAttribute('aria-live', 'polite');
  let reset: ReturnType<typeof setTimeout> | undefined;
  const flash = (label: string, className: string) => {
    clearTimeout(reset);
    copy.textContent = label;
    copy.className = className;
    reset = setTimeout(() => {
      copy.textContent = 'Copy';
      copy.className = '';
    }, 2000);
  };
  copy.onclick = () => {
    void navigator.clipboard.writeText(text).then(
      () => flash('Copied ✓', 'copied'),
      () => flash('Copy failed: select the text and copy it', 'copy-failed'),
    );
  };
  return copy;
}

function renderRecoveryKey(recoveryKey: string): void {
  const copy = copyButton(recoveryKey);
  render(
    root,
    h('h1', { textContent: 'Save your recovery key' }),
    h('p', {
      textContent:
        'If you forget your passphrase, this key is the only way to get your data back. It is shown once. Store it somewhere safe, such as a password manager.',
    }),
    h('div', { className: 'recovery', textContent: recoveryKey }),
    h(
      'div',
      { className: 'row recovery-actions' },
      copy,
      h('button', { className: 'primary', textContent: 'I saved it', onclick: () => void refresh() }),
    ),
  );
}

/** New device: join a code shown on a signed-in device. */
function renderPairNew(): void {
  stopPolling?.();
  const code = h('input', {
    type: 'text',
    placeholder: 'Code shown on your other device',
    required: true,
    autocomplete: 'off',
    spellcheck: false,
  });
  const serverUrl = serverField();
  const server = serverBlock(serverUrl);
  const deviceName = deviceNameField();
  const replace = replaceLocalField();
  const error = h('div', { className: 'error' });
  const submit = h('button', { className: 'primary', type: 'submit', textContent: 'Continue' });
  const scanButton = h('button', { type: 'button', textContent: 'Scan QR code' });
  const scanner = h('div', { className: 'scanner', hidden: true });
  const video = h('video', { playsInline: true, muted: true });
  const scanCancel = h('button', { type: 'button', textContent: 'Cancel scan' });
  scanner.append(video, scanCancel);
  const form = h(
    'form',
    {},
    h('label', {}, 'Pairing code', code),
    h('div', { className: 'row' }, scanButton),
    scanner,
    server.element,
    h('label', {}, 'Name for this device', deviceName),
    replace.element,
    h('div', { className: 'row' }, submit),
    error,
  );

  /** A link carries its server: fill it in, so only the code needs typing otherwise. */
  const useLink = (): string => {
    const parsed = parsePairingLink(code.value);
    if (parsed.serverUrl && parsed.serverUrl !== serverUrl.value) {
      serverUrl.value = parsed.serverUrl;
      serverUrl.dispatchEvent(new Event('input'));
      serverUrl.dispatchEvent(new Event('change'));
    }
    return parsed.code;
  };
  const labelSubmit = () => {
    let host = '';
    try {
      host = new URL(serverUrl.value).host;
    } catch {
      // not a URL yet
    }
    submit.textContent = host ? `Continue to ${host}` : 'Continue';
  };
  code.addEventListener('change', () => {
    try {
      useLink();
      error.textContent = '';
    } catch (err) {
      error.textContent = message(err);
    }
    labelSubmit();
  });
  serverUrl.addEventListener('input', labelSubmit);

  let scanning: AbortController | undefined;
  const stopScan = () => {
    scanning?.abort();
    scanning = undefined;
    scanner.hidden = true;
    scanButton.hidden = false;
  };
  scanButton.onclick = () => {
    error.textContent = '';
    scanning = new AbortController();
    scanner.hidden = false;
    scanButton.hidden = true;
    const { signal } = scanning;
    scanQr(video, signal).then(
      (text) => {
        stopScan();
        code.value = text.trim();
        code.dispatchEvent(new Event('change'));
        // Asking for the server's permission needs a click, so the user continues from here.
        submit.focus();
      },
      (err: unknown) => {
        stopScan();
        if (!signal.aborted) error.textContent = cameraMessage(err);
      },
    );
  };
  scanCancel.onclick = stopScan;

  form.onsubmit = (e) => {
    e.preventDefault();
    stopScan();
    let pairingCode: string;
    try {
      pairingCode = useLink();
    } catch (err) {
      error.textContent = message(err);
      return;
    }
    if (!replace.confirmed()) return;
    // permissions.request must run synchronously inside the click's user gesture.
    const access = requestServerAccess(serverUrl.value, replace.checkbox.checked);
    void busy(form, error, async () => {
      await access;
      const offer = await send('joinStart', {
        serverUrl: serverUrl.value,
        code: pairingCode,
        deviceName: deviceName.value.trim(),
        replaceLocal: replace.checkbox.checked,
      });
      showAccount(offer);
    });
  };
  render(
    root,
    h('h1', { textContent: 'Pair with a device' }),
    h('p', {
      className: 'muted',
      textContent:
        'Adds this browser using a device that is already signed in. On that device, open these settings and choose "Show a code for a new device". No passphrase needed.',
    }),
    form,
    otherWays('pair'),
  );
  labelSubmit();

  const showAccount = ({ login, deviceName: from }: { login: string; deviceName: string }) => {
    const error = h('div', { className: 'error' });
    const join = h('button', { className: 'primary', textContent: 'Join' });
    const cancel = h('button', { textContent: 'Cancel', onclick: () => void send('joinCancel', {}).then(renderPairNew) });
    const buttons = h('div', { className: 'row' }, join, cancel);
    join.onclick = () => void busy(buttons, error, async () => showSas((await send('joinAccept', {})).sas, from));
    render(
      root,
      h('h1', { textContent: 'Pair with a device' }),
      h('p', {}, 'Join ', h('strong', { textContent: login }), "'s account from ", h('strong', { textContent: from }), '?'),
      h('p', { className: 'muted', textContent: "Only join if it's your account and you started this yourself." }),
      buttons,
      error,
    );
  };

  const showSas = (sas: string, from: string) => {
    const status = h('p', { className: 'muted', textContent: 'Waiting for approval…' });
    const error = h('div', { className: 'error' });
    const cancel = h('button', {
      textContent: 'Cancel',
      onclick: () => void send('joinCancel', {}).then(renderPairNew),
    });
    render(
      root,
      h('h1', { textContent: 'Pair with a device' }),
      h('p', {}, 'Enter this number on ', h('strong', { textContent: from }), ':'),
      h('div', { className: 'sas', textContent: formatSas(sas) }),
      status,
      error,
      h('div', { className: 'row' }, cancel),
    );
    let stopped = false;
    stopPolling = () => (stopped = true);
    const tick = async () => {
      if (stopped) return;
      try {
        const progress = await send('joinPoll', {});
        if (progress.state === 'done') {
          stopped = true;
          return void refresh();
        }
        if (progress.state === 'gone' || progress.state === 'none') {
          stopped = true;
          status.textContent = '';
          error.textContent = 'The other device cancelled, or the code expired.';
          cancel.textContent = 'Start over';
          return;
        }
        error.textContent = '';
      } catch (err) {
        error.textContent = message(err);
      }
      setTimeout(() => void tick(), POLL_MS);
    };
    void tick();
  };
}

function renderRecover(): void {
  stopPolling?.();
  const serverUrl = serverField();
  const login = h('input', { type: 'text', autocomplete: 'username', required: true });
  const recoveryKey = h('input', { type: 'text', required: true, autocomplete: 'off', spellcheck: false });
  const passphrase = h('input', { type: 'password', autocomplete: 'new-password', required: true });
  const confirmField = h('input', { type: 'password', autocomplete: 'new-password', required: true });
  const deviceName = deviceNameField();
  const error = h('div', { className: 'error' });
  const form = h(
    'form',
    {},
    h('label', {}, 'Server', serverUrl),
    h('label', {}, 'Login (email or username)', login),
    h('label', {}, 'Recovery key', recoveryKey),
    h('label', {}, 'New passphrase', passphrase),
    h('label', {}, 'Confirm new passphrase', confirmField),
    h('label', {}, 'Name for this device', deviceName),
    h('button', { className: 'primary', type: 'submit', textContent: 'Recover account' }),
    error,
  );
  form.onsubmit = (e) => {
    e.preventDefault();
    const access = requestServerAccess(serverUrl.value);
    void busy(form, error, async () => {
      checkNewPassphrase(passphrase.value, confirmField.value);
      await access;
      await send('recover', {
        serverUrl: serverUrl.value,
        login: login.value,
        passphrase: passphrase.value,
        recoveryKey: recoveryKey.value,
        deviceName: deviceName.value.trim(),
      });
      await refresh();
    });
  };
  render(
    root,
    h('h1', { textContent: 'Recover your account' }),
    h('p', {
      className: 'muted',
      textContent: 'Use the recovery key you saved when creating the account, and choose a new passphrase.',
    }),
    form,
    otherWays('recover'),
  );
}

// ---------------------------------------------------------------- helpers

function formatSas(sas: string): string {
  return `${sas.slice(0, 3)} ${sas.slice(3)}`;
}

/** QR code of the pairing link, for the new device to scan. */
function qrFor(text: string): Node {
  const qr = qrcode(0, 'M');
  qr.addData(text);
  qr.make();
  // The SVG is generated locally from our own code string, never from remote data.
  const svg = new DOMParser().parseFromString(qr.createSvgTag({ cellSize: 4, margin: 2 }), 'image/svg+xml');
  return h('div', { className: 'qr' }, document.importNode(svg.documentElement, true));
}

refresh().catch((err: unknown) => render(root, h('p', { className: 'error', textContent: String(err) })));
