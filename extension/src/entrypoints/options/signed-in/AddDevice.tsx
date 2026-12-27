import { useEffect, useRef, useState } from 'preact/hooks';

import { send } from '@/lib/messages';
import { parsePairingLink } from '@/lib/pairing-link';
import { devicesItem } from '@/lib/page-state';
import { CopyButton, Form } from '@/ui/components';
import { errorMessage, useBusy, usePoll, useStorageItem } from '@/ui/hooks';

import { POLL_MS } from '../helpers';

const PAIRING_WARNING = "Anyone who scans this can ask to join your account. Don't show it on a call or screen share.";

interface Offer {
  code: string;
  link: string;
  expires: number;
}

type Step = { step: 'start'; note?: string } | ({ step: 'code' } & Offer) | { step: 'confirm'; deviceName: string };

/**
 * Signed-in device: show a code for a new device, then check the number it shows. Draws the head of
 * the card it sits in, with the button that starts this, and the steps under it.
 */
export function AddDevice({ title, onAdded }: { title: string; onAdded: () => void }) {
  const [step, setStep] = useState<Step>({ step: 'start' });
  const { busy, error, run } = useBusy();
  const cancel = (note?: string) => {
    void send('offerCancel', {}).catch(() => undefined);
    setStep({ step: 'start', note });
  };
  return (
    <>
      <div class="card-head">
        <h2>{title}</h2>
        {step.step === 'start' && (
          <button
            class="primary"
            type="button"
            disabled={busy}
            onClick={() => void run(async () => setStep({ step: 'code', ...(await send('offerStart', {})) }))}
          >
            + Pair a new device
          </button>
        )}
      </div>
      <div class="error" role="alert">
        {error}
      </div>
      {step.step === 'start' && step.note && <p role="status">{step.note}</p>}
      {step.step !== 'start' && (
        <div class="pairing-flow">
          {step.step === 'code' && (
            <ShowCode
              offer={step}
              onJoined={(deviceName) => setStep({ step: 'confirm', deviceName })}
              onExpired={() => cancel('That code has expired.')}
              onCancel={() => cancel()}
            />
          )}
          {step.step === 'confirm' && (
            <Confirm
              deviceName={step.deviceName}
              onAdded={(deviceName) => {
                // Back to the start, so another device can be added without reloading.
                setStep({ step: 'start', note: `Added ${deviceName}.` });
                onAdded();
              }}
              onGaveUp={() => setStep({ step: 'start', note: 'Too many wrong numbers, so the pairing was cancelled.' })}
              onCancel={() => cancel()}
            />
          )}
        </div>
      )}
    </>
  );
}

function ShowCode(props: {
  offer: Offer;
  onJoined: (deviceName: string) => void;
  onExpired: () => void;
  onCancel: () => void;
}) {
  const { code, link, expires } = props.offer;
  const [error, setError] = useState('');
  const [left, setLeft] = useState(() => Math.ceil((expires - Date.now()) / 1000));
  usePoll(() => {
    const seconds = Math.ceil((expires - Date.now()) / 1000);
    if (seconds <= 0) props.onExpired();
    else setLeft(seconds);
  }, 1000);
  usePoll(async (active) => {
    try {
      const progress = await send('offerPoll', {});
      if (!active()) return;
      if (progress.state === 'joined') return props.onJoined(progress.deviceName);
      if (progress.state === 'gone' || progress.state === 'none') return props.onExpired();
      setError('');
    } catch (err) {
      if (active()) setError(errorMessage(err));
    }
  }, POLL_MS);
  return (
    <>
      <p>On the new device, choose "Pair with a device" and scan this code:</p>
      <Qr text={link} />
      <p class="error">{PAIRING_WARNING}</p>
      <p class="muted">Or enter this code there, with this server ({parsePairingLink(link).serverUrl}):</p>
      <div class="pairing-code" aria-label={code}>
        {groupsOfFour(code).map((group, i) => (
          <span key={i}>{group}</span>
        ))}
      </div>
      <div class="row">
        <CopyButton text={code} />
        <button type="button" onClick={props.onCancel}>
          Cancel
        </button>
      </div>
      <p class="muted">{`Code expires in ${Math.floor(left / 60)}:${String(left % 60).padStart(2, '0')}`}</p>
      <p class="muted">Waiting for the new device…</p>
      <div class="error" role="alert">
        {error}
      </div>
    </>
  );
}

/** QR code of the pairing link, for the new device to scan. The generator loads when first needed. */
function Qr({ text }: { text: string }) {
  const box = useRef<HTMLDivElement>(null);
  useEffect(() => {
    let live = true;
    void import('qrcode-generator').then(({ default: qrcode }) => {
      if (!live) return;
      const qr = qrcode(0, 'M');
      qr.addData(text);
      qr.make();
      // The SVG is generated locally from our own code string, never from remote data.
      const svg = new DOMParser().parseFromString(qr.createSvgTag({ cellSize: 4, margin: 2 }), 'image/svg+xml');
      box.current?.replaceChildren(document.importNode(svg.documentElement, true));
    });
    return () => {
      live = false;
    };
  }, [text]);
  return <div class="qr" ref={box} />;
}

function Confirm(props: {
  deviceName: string;
  onAdded: (deviceName: string) => void;
  onGaveUp: () => void;
  onCancel: () => void;
}) {
  const [sas, setSas] = useState('');
  const others = (useStorageItem(devicesItem) ?? []).filter((d) => !d.current);
  // A browser set up again usually keeps its name: offer to replace the one device that has it.
  const sameName = others.filter((d) => d.name === props.deviceName);
  const [replaces, setReplaces] = useState<string>();
  const replaced = replaces ?? (sameName.length === 1 ? sameName[0]!.id : '');
  const { busy, error, run } = useBusy();
  const input = useRef<HTMLInputElement>(null);
  useEffect(() => input.current?.focus(), []);
  const submit = () =>
    void run(async () => {
      const result = await send('offerConfirm', { sas, replaces: replaced || undefined });
      if (result.state === 'wrong') {
        setSas('');
        throw new Error(`That isn't the number it shows. ${result.left} ${result.left === 1 ? 'try' : 'tries'} left.`);
      }
      if (result.state === 'cancelled') return props.onGaveUp();
      props.onAdded(result.deviceName);
    });
  return (
    <Form busy={busy} onSubmit={submit}>
      <p>
        <strong>{props.deviceName}</strong> wants to join your account.
      </p>
      <label>
        Enter the 6-digit number it shows
        <input
          type="text"
          inputMode="numeric"
          autocomplete="off"
          required
          maxLength={7}
          placeholder="123 456"
          ref={input}
          value={sas}
          onInput={(e) => setSas(e.currentTarget.value)}
        />
      </label>
      {others.length > 0 && (
        <label>
          Is this a browser you set up again?
          <select value={replaced} onChange={(e) => setReplaces(e.currentTarget.value)}>
            <option value="">No, it is a new device</option>
            {others.map((d) => (
              <option key={d.id} value={d.id}>
                {`Yes, replace ${d.name}`}
              </option>
            ))}
          </select>
          <span class="muted">The device you replace is signed out and removed.</span>
        </label>
      )}
      <div class="row">
        <button class="primary" type="submit">
          Add device
        </button>
        <button type="button" onClick={props.onCancel}>
          Cancel
        </button>
      </div>
      <div class="error" role="alert">
        {error}
      </div>
    </Form>
  );
}

/** The code in groups of four, so lines break between them and it is easier to read aloud. */
function groupsOfFour(code: string): string[] {
  return code.match(/.{1,4}/g) ?? [code];
}
