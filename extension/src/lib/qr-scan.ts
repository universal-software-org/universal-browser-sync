// Reads a QR code from the camera or a photo, for entering a pairing code without typing it.
//
// Uses the browser's BarcodeDetector where it reads QR codes (Chrome on macOS, Android and
// ChromeOS), and otherwise the same API from the barcode-detector ponyfill: ZXing compiled to
// WebAssembly, loaded only when the camera opens.
import type { setZXingModuleOverrides } from 'barcode-detector/ponyfill';
import zxingWasmUrl from 'zxing-wasm/reader/zxing_reader.wasm?url';

const INTERVAL_MS = 120;

type ZXingModuleOverrides = Parameters<typeof setZXingModuleOverrides>[0];

export interface Detector {
  detect(source: ImageBitmapSource): Promise<{ rawValue: string }[]>;
}

interface DetectorClass {
  new (opts: { formats: string[] }): Detector;
  getSupportedFormats(): Promise<string[]>;
}

/**
 * ZXing's detector. Its WebAssembly comes from the extension itself: by default the library
 * fetches it from a CDN, and an extension must not run code it downloads.
 */
export async function zxingDetector(overrides?: ZXingModuleOverrides): Promise<Detector> {
  const { BarcodeDetector, setZXingModuleOverrides } = await import('barcode-detector/ponyfill');
  setZXingModuleOverrides(
    overrides ?? {
      locateFile: (path: string, prefix: string) => (path.endsWith('.wasm') ? zxingWasmUrl : prefix + path),
    },
  );
  return new BarcodeDetector({ formats: ['qr_code'] });
}

async function detector(): Promise<Detector> {
  const Native = (globalThis as { BarcodeDetector?: DetectorClass }).BarcodeDetector;
  try {
    if (Native && (await Native.getSupportedFormats()).includes('qr_code')) return new Native({ formats: ['qr_code'] });
  } catch {
    // Fall back to ZXing.
  }
  return zxingDetector();
}

/** The first QR code in `source`, or null if there is none (or the frame can't be read). */
export async function readQr(detector: Detector, source: ImageBitmapSource): Promise<string | null> {
  try {
    return (await detector.detect(source))[0]?.rawValue ?? null;
  } catch {
    return null;
  }
}

/** The first QR code in a photo or image file, or null if there is none. */
export async function readQrFromImage(file: Blob): Promise<string | null> {
  const [qr, bitmap] = await Promise.all([detector(), createImageBitmap(file)]);
  try {
    return await readQr(qr, bitmap);
  } finally {
    bitmap.close();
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
    const [qr] = await Promise.all([detector(), video.play()]);
    for (;;) {
      if (signal.aborted) throw new DOMException('Scan cancelled', 'AbortError');
      if (video.videoWidth > 0) {
        const found = await readQr(qr, video);
        if (found) return found;
      }
      await new Promise((r) => setTimeout(r, INTERVAL_MS));
    }
  } finally {
    stop();
    video.srcObject = null;
  }
}
