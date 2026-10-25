import { useEffect, useRef, useState } from 'preact/hooks';
import { browser } from 'wxt/browser';

import { send } from '@/lib/messages';
import { parsePairingLink } from '@/lib/pairing-link';
import { readQrFromImage, scanQr } from '@/lib/qr-scan';
import { Form } from '@/ui/components';
import { errorMessage, useBusy, usePoll } from '@/ui/hooks';

import { useApp } from '../context';
import { OtherWays, ReplaceLocalField, ServerField, confirmReplace, useDeviceName, useServerUrl } from '../fields';
import { POLL_MS, cameraMessage, formatSas, hostOf, requestServerAccess } from '../helpers';

type Step = { step: 'form' } | { step: 'account'; login: string; from: string } | { step: 'sas'; from: string };

/** New device: join a code shown on a signed-in device. */
export function PairNew() {
  const [step, setStep] = useState<Step>({ step: 'form' });
  const startOver = () => void send('joinCancel', {}).finally(() => setStep({ step: 'form' }));
  return (
    <>
      <h1>Pair with a device</h1>
      {step.step === 'form' && <PairForm onOffer={(login, from) => setStep({ step: 'account', login, from })} />}
      {step.step === 'account' && (
        <JoinAccount
          login={step.login}
          from={step.from}
          onAccepted={() => setStep({ step: 'sas', from: step.from })}
          onCancel={startOver}
        />
      )}
      {step.step === 'sas' && <ShowSas from={step.from} onCancel={startOver} />}
    </>
  );
}

function PairForm({ onOffer }: { onOffer: (login: string, from: string) => void }) {
  const { optionalCollections } = useApp();
  const [code, setCode] = useState('');
  const [serverUrl, setServerUrl] = useServerUrl();
  const [deviceName, setDeviceName] = useDeviceName();
  const [replace, setReplace] = useState(false);
  const [scanning, setScanning] = useState(false);
  // Firefox for Android never gives an extension page the camera, so there the phone's camera
  // app takes a photo instead; elsewhere, once the live camera is refused.
  const [photoOnly, setPhotoOnly] = useState(false);
  const { busy, error, setError, run } = useBusy();
  const video = useRef<HTMLVideoElement>(null);
  const photo = useRef<HTMLInputElement>(null);
  const submitButton = useRef<HTMLButtonElement>(null);

  /** A link carries its server: fill it in, so only the code needs typing otherwise. */
  const applyLink = (input: string): string => {
    const parsed = parsePairingLink(input);
    if (parsed.serverUrl) setServerUrl(parsed.serverUrl);
    return parsed.code;
  };
  const codeChanged = (input: string) => {
    try {
      applyLink(input);
      setError('');
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  useEffect(() => {
    browser.runtime.getPlatformInfo().then(
      (info) => info.os === 'android' && setPhotoOnly(true),
      () => undefined,
    );
  }, []);

  const scanned = (text: string) => {
    setCode(text.trim());
    codeChanged(text.trim());
    // Asking for the server's permission needs a click, so the user continues from here.
    submitButton.current?.focus();
  };

  // The camera runs while `scanning`, and stops when it ends or this form goes away.
  useEffect(() => {
    if (!scanning) return;
    const scan = new AbortController();
    scanQr(video.current!, scan.signal).then(
      (text) => {
        setScanning(false);
        scanned(text);
      },
      (err: unknown) => {
        if (scan.signal.aborted) return;
        setScanning(false);
        if (err instanceof DOMException && err.name === 'NotAllowedError') setPhotoOnly(true);
        setError(cameraMessage(err));
      },
    );
    return () => scan.abort();
  }, [scanning]);

  const photoTaken = async (input: HTMLInputElement) => {
    const file = input.files?.[0];
    // Cleared so that picking the same photo again still counts as a change.
    input.value = '';
    if (!file) return;
    try {
      const text = await readQrFromImage(file);
      if (text) scanned(text);
      else setError('No QR code found in the photo. Try again closer, or type the code.');
    } catch (err) {
      setError(`Could not read the photo: ${errorMessage(err)}`);
    }
  };

  const submit = () => {
    setScanning(false);
    let pairingCode: string;
    try {
      pairingCode = applyLink(code);
    } catch (err) {
      setError(errorMessage(err));
      return;
    }
    if (!confirmReplace(replace)) return;
    // The link's server, if it carried one; the state above only has it on the next draw.
    const url = parsePairingLink(code).serverUrl ?? serverUrl;
    // permissions.request must run synchronously inside the click's user gesture.
    const access = requestServerAccess(url, replace ? [...optionalCollections] : []);
    access.catch(() => undefined); // reported by the await below
    void run(async () => {
      await access;
      const offer = await send('joinStart', {
        serverUrl: url,
        code: pairingCode,
        deviceName: deviceName.trim(),
        replaceLocal: replace,
      });
      onOffer(offer.login, offer.deviceName);
    });
  };

  const host = hostOf(serverUrl);
  return (
    <>
      <p class="muted">
        Adds this browser using a device that is already signed in. On that device, open these settings and choose "Show
        a code for a new device". No passphrase needed.
      </p>
      <Form busy={busy} onSubmit={submit}>
        <label>
          Pairing code
          <input
            type="text"
            placeholder="Code shown on your other device"
            required
            autocomplete="off"
            spellcheck={false}
            value={code}
            onInput={(e) => setCode(e.currentTarget.value)}
            onChange={(e) => codeChanged(e.currentTarget.value)}
          />
        </label>
        <div class="row">
          <button
            type="button"
            hidden={scanning}
            onClick={() => {
              setError('');
              if (photoOnly) photo.current?.click();
              else setScanning(true);
            }}
          >
            {photoOnly ? 'Take a photo of the QR code' : 'Scan QR code'}
          </button>
          <input
            ref={photo}
            type="file"
            accept="image/*"
            capture="environment"
            hidden
            onChange={(e) => void photoTaken(e.currentTarget)}
          />
        </div>
        <div class="scanner" hidden={!scanning}>
          <video ref={video} playsInline muted />
          <button type="button" onClick={() => setScanning(false)}>
            Cancel scan
          </button>
        </div>
        <ServerField value={serverUrl} onInput={setServerUrl} />
        <label>
          Name for this device
          <input
            type="text"
            required
            maxLength={64}
            value={deviceName}
            onInput={(e) => setDeviceName(e.currentTarget.value)}
          />
        </label>
        <ReplaceLocalField checked={replace} onChange={setReplace} />
        <div class="row">
          <button class="primary" type="submit" ref={submitButton}>
            {host ? `Continue to ${host}` : 'Continue'}
          </button>
        </div>
        <div class="error" role="alert">
          {error}
        </div>
      </Form>
      <OtherWays current="pair" />
    </>
  );
}

function JoinAccount(props: { login: string; from: string; onAccepted: () => void; onCancel: () => void }) {
  const { busy, error, run } = useBusy();
  return (
    <>
      <p>
        Join <strong>{props.login}</strong>'s account from <strong>{props.from}</strong>?
      </p>
      <p class="muted">Only join if it's your account and you started this yourself.</p>
      <div class="row">
        <button
          class="primary"
          disabled={busy}
          onClick={() => void run(async () => (await send('joinAccept', {}), props.onAccepted()))}
        >
          Join
        </button>
        <button disabled={busy} onClick={props.onCancel}>
          Cancel
        </button>
      </div>
      <div class="error" role="alert">
        {error}
      </div>
    </>
  );
}

function ShowSas(props: { from: string; onCancel: () => void }) {
  const [sas, setSas] = useState('');
  const { refresh } = useApp();
  const [ended, setEnded] = useState<'done' | 'gone'>();
  const gone = ended === 'gone';
  const [error, setError] = useState('');
  usePoll(
    async (active) => {
      try {
        const progress = await send('joinPoll', {});
        if (!active()) return;
        if (progress.sas) setSas(progress.sas);
        if (progress.state === 'done') {
          setEnded('done');
          return void refresh();
        }
        if (progress.state === 'gone' || progress.state === 'none') {
          setEnded('gone');
          setError('The other device cancelled, or the code expired.');
          return;
        }
        setError('');
      } catch (err) {
        if (active()) setError(errorMessage(err));
      }
    },
    POLL_MS,
    !ended,
  );
  return (
    <>
      <p>
        Enter this number on <strong>{props.from}</strong>:
      </p>
      <div class="sas">{sas ? formatSas(sas) : '…'}</div>
      <p class="muted">{gone ? '' : sas ? 'Waiting for approval…' : 'Exchanging keys…'}</p>
      <div class="error" role="alert">
        {error}
      </div>
      <div class="row">
        <button onClick={props.onCancel}>{gone ? 'Start over' : 'Cancel'}</button>
      </div>
    </>
  );
}
