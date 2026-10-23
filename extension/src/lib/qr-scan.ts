// Reads a QR code from the camera, for entering a pairing code without typing it.
// Uses the browser's BarcodeDetector where it exists (Chrome) and jsQR elsewhere (Firefox).
import jsQR from 'jsqr';

/** Frames are scaled to this width before decoding; QR codes survive it and it keeps jsQR quick. */
const MAX_WIDTH = 640;
const INTERVAL_MS = 120;

export function decodeQr(data: Uint8ClampedArray, width: number, height: number): string | null {
  return jsQR(data, width, height, { inversionAttempts: 'dontInvert' })?.data ?? null;
}

interface Detector {
  detect(source: HTMLVideoElement): Promise<{ rawValue: string }[]>;
}

function nativeDetector(): Detector | null {
  const Ctor = (globalThis as { BarcodeDetector?: new (opts: { formats: string[] }) => Detector }).BarcodeDetector;
  try {
    return Ctor ? new Ctor({ formats: ['qr_code'] }) : null;
  } catch {
    return null;
  }
}

/**
 * Starts the camera in `video` and resolves with the first QR code it sees.
 * Rejects if the camera can't be used; resolves nothing and stops quietly when `signal` aborts.
 */
export async function scanQr(video: HTMLVideoElement, signal: AbortSignal): Promise<string> {
  const stream = await navigator.mediaDevices.getUserMedia({ video: { facingMode: 'environment' }, audio: false });
  const stop = () => stream.getTracks().forEach((t) => t.stop());
  try {
    video.srcObject = stream;
    video.muted = true;
    await video.play();
    const detector = nativeDetector();
    const canvas = document.createElement('canvas');
    const ctx = canvas.getContext('2d', { willReadFrequently: true });
    for (;;) {
      if (signal.aborted) throw new DOMException('Scan cancelled', 'AbortError');
      if (video.videoWidth > 0) {
        const found = detector ? await detectNative(detector, video) : decodeFrame(video, canvas, ctx);
        if (found) return found;
      }
      await new Promise((r) => setTimeout(r, INTERVAL_MS));
    }
  } finally {
    stop();
    video.srcObject = null;
  }
}

async function detectNative(detector: Detector, video: HTMLVideoElement): Promise<string | null> {
  try {
    return (await detector.detect(video))[0]?.rawValue ?? null;
  } catch {
    return null;
  }
}

function decodeFrame(
  video: HTMLVideoElement,
  canvas: HTMLCanvasElement,
  ctx: CanvasRenderingContext2D | null,
): string | null {
  if (!ctx) return null;
  const scale = Math.min(1, MAX_WIDTH / video.videoWidth);
  canvas.width = Math.round(video.videoWidth * scale);
  canvas.height = Math.round(video.videoHeight * scale);
  ctx.drawImage(video, 0, 0, canvas.width, canvas.height);
  const frame = ctx.getImageData(0, 0, canvas.width, canvas.height);
  return decodeQr(frame.data, frame.width, frame.height);
}
