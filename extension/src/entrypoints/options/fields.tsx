// Fields shared by the sign-in, pairing and recovery screens.
import { useEffect, useId, useRef, useState } from 'preact/hooks';

import type { ServerCheck } from '@/background/server';
import { send } from '@/lib/messages';
import { INSECURE_WARNING, isInsecureServer } from '@/lib/server-url';
import { errorMessage } from '@/ui/hooks';

import { useApp } from './context';
import { defaultDeviceName, deviceNameFor, hasPlatformHint, isBrave, platformName } from './device-name';
import { SELF_HOSTING } from './links';
import { DEFAULT_SERVER, requestServerAccess } from './server-access';

/** The server address, filled with the most recent known server while it is empty. */
export function useServerUrl() {
  const { knownServers } = useApp();
  const [url, setUrl] = useState(DEFAULT_SERVER);
  // So a returning user can just continue.
  useEffect(() => {
    const recent = knownServers?.[0];
    if (recent) setUrl((u) => u || recent);
  }, [knownServers]);
  return [url, setUrl] as const;
}

/** The device name, starting from a guess that sharpens if the user hasn't typed over it. */
export function useDeviceName() {
  const [guess] = useState(defaultDeviceName);
  const [name, setName] = useState(guess);
  useEffect(() => {
    if (import.meta.env.BROWSER !== 'firefox' && guess.startsWith('Chrome')) {
      void isBrave().then((brave) => brave && setName((n) => (n === guess ? deviceNameFor('Brave') : n)));
    }
    // Firefox has no userAgentData, so the platform comes from the extension API instead.
    if (!hasPlatformHint()) {
      void platformName().then((platform) => platform && setName((n) => (n === guess ? `${guess} on ${platform}` : n)));
    }
  }, []);
  return [name, setName] as const;
}

/** The server address, device name and replace-local-data choice that the sign-in, pairing and recovery screens all ask for. */
export function useConnectionForm() {
  const [serverUrl, setServerUrl] = useServerUrl();
  const [deviceName, setDeviceName] = useDeviceName();
  const [replace, setReplace] = useState(false);
  return { serverUrl, setServerUrl, deviceName, setDeviceName, replace, setReplace };
}

/** The text field for this device's name, shared by the sign-in, pairing and recovery screens. */
export function DeviceNameField(props: { value: string; onInput: (value: string) => void }) {
  return (
    <label>
      Name for this device
      <input
        type="text"
        required
        maxLength={64}
        value={props.value}
        onInput={(e) => props.onInput(e.currentTarget.value)}
      />
    </label>
  );
}

type Mark = 'unknown' | 'checking' | 'ok' | 'bad';
const MARKS: Record<Mark, string> = { unknown: '○', checking: '…', ok: '✓', bad: '✕' };
/** Typing pauses this long before the address is checked. */
const CHECK_DELAY_MS = 400;

/**
 * The server address with a reachability mark and a Check button. `onCheck` hears each result, or
 * `undefined` while there is none.
 */
export function ServerField(props: {
  value: string;
  onInput?: (value: string) => void;
  readOnly?: boolean;
  onCheck?: (check: ServerCheck | undefined) => void;
}) {
  const [mark, setMark] = useState<{ state: Mark; detail: string }>({ state: 'unknown', detail: '' });
  const latest = useRef(0);
  const onCheck = useRef(props.onCheck);
  onCheck.current = props.onCheck;

  const check = async (url: string): Promise<void> => {
    const mine = ++latest.current;
    onCheck.current?.(undefined);
    if (!url.trim()) return setMark({ state: 'unknown', detail: '' });
    setMark({ state: 'checking', detail: 'Checking…' });
    try {
      const reply = await send('checkServer', { serverUrl: url });
      if (mine !== latest.current) return; // a newer check replaced this one
      setMark({
        state: reply.state === 'ok' ? 'ok' : reply.state === 'error' ? 'bad' : 'unknown',
        detail: reply.message,
      });
      onCheck.current?.(reply);
    } catch (err) {
      if (mine === latest.current) setMark({ state: 'bad', detail: errorMessage(err) });
    }
  };

  // The first check is silent and immediate: it reports "press Check" if the browser has not
  // granted access yet. Later ones wait for typing to pause.
  const first = useRef(true);
  useEffect(() => {
    const delay = first.current ? 0 : CHECK_DELAY_MS;
    first.current = false;
    const timer = setTimeout(() => void check(props.value), delay);
    return () => clearTimeout(timer);
  }, [props.value]);

  // The click is the user gesture the permission prompt needs, so ask before awaiting anything.
  const checkNow = () => {
    const url = props.value;
    requestServerAccess(url).then(
      () => check(url),
      (err: unknown) => setMark({ state: 'bad', detail: errorMessage(err) }),
    );
  };

  const inputId = useId();
  return (
    <div class="stack">
      <div class="field-group">
        <div class="label-head">
          <label for={inputId}>Server</label>
          {!props.readOnly && (
            <a href={SELF_HOSTING} target="_blank" rel="noopener noreferrer">
              Set up your own
            </a>
          )}
        </div>
        <div class="server-row">
          <input
            id={inputId}
            type="url"
            value={props.value}
            readOnly={props.readOnly}
            onInput={(e) => props.onInput?.(e.currentTarget.value)}
            placeholder="https://sync.example.com"
            required
            autocomplete="on"
            list="known-servers"
          />
          <span
            class={`status ${mark.state === 'ok' || mark.state === 'bad' ? mark.state : ''}`}
            title={mark.detail || 'Not checked yet'}
          >
            {MARKS[mark.state]}
          </span>
          <button type="button" onClick={checkNow}>
            Check
          </button>
        </div>
      </div>
      <div class="muted">{mark.detail}</div>
      <div class="error" hidden={!isInsecureServer(props.value)}>
        {INSECURE_WARNING}
      </div>
    </div>
  );
}

export const REPLACE_WARNING =
  'Deletes all bookmarks and history in this browser. Once you turn on bookmark and history sync, only what is in your account will be here. If this browser also syncs with Google, Microsoft or Firefox, those deletions can sync there too.';

/**
 * Asked at submit time, so the box can still be unticked after reading the warning. The answer is a
 * second click on a submit button, so the form's handler still runs inside a click and can ask for
 * permissions. `ok()` in the submit handler says whether to go on; `asking` says to show the question.
 */
export function useReplaceConfirm(replace: boolean) {
  const [asked, setAsked] = useState(false);
  const yes = useRef(false);
  const asking = asked && replace;
  return {
    asking,
    ok(): boolean {
      const confirmed = yes.current;
      yes.current = false;
      setAsked(replace && !confirmed);
      return !replace || confirmed;
    },
    accept: () => void (yes.current = true),
    cancel: () => setAsked(false),
  };
}

/**
 * The question and its buttons, after the form's own submit button. That one is disabled while this
 * shows, so pressing Enter in a field doesn't answer for the user.
 */
export function ReplaceConfirm({ confirm }: { confirm: ReturnType<typeof useReplaceConfirm> }) {
  if (!confirm.asking) return null;
  return (
    <div class="card danger-zone" role="group" aria-label="Confirm replacing local data">
      <p>Delete all bookmarks and history in this browser and continue?</p>
      <div class="row">
        <button type="submit" class="danger" onClick={confirm.accept}>
          Delete and continue
        </button>
        <button type="button" onClick={confirm.cancel}>
          Cancel
        </button>
      </div>
    </div>
  );
}

/** "Replace all data on this device": a checkbox with its warning, for existing accounts only. */
export function ReplaceLocalField(props: { checked: boolean; onChange: (checked: boolean) => void; hidden?: boolean }) {
  const { optionalCollections } = useApp();
  // Nothing to replace in a browser that can't sync history or bookmarks.
  return (
    <div hidden={props.hidden || optionalCollections.size === 0}>
      <label class="check">
        <input type="checkbox" checked={props.checked} onChange={(e) => props.onChange(e.currentTarget.checked)} />
        {' Replace all data on this device'}
      </label>
      <p class="muted">{REPLACE_WARNING}</p>
    </div>
  );
}

/** "Sign in with passphrase", "Pair with a device", "Use recovery key": the screens not shown. */
export function OtherWays({ current }: { current: 'signIn' | 'pair' | 'recover' }) {
  const { go } = useApp();
  return (
    <div class="row other-ways">
      <span class="muted other-ways-label">Other ways to set up</span>
      <div class="row other-ways-buttons">
        {current !== 'signIn' && (
          <button type="button" onClick={() => go({ name: 'signIn' })}>
            Sign in with passphrase
          </button>
        )}
        {current !== 'pair' && (
          <button type="button" onClick={() => go({ name: 'pair' })}>
            Pair with a device
          </button>
        )}
        {current !== 'recover' && (
          <button type="button" onClick={() => go({ name: 'recover' })}>
            Use recovery key
          </button>
        )}
      </div>
    </div>
  );
}
