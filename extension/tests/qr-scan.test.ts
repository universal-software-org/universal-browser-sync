import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import qrcode from 'qrcode-generator';
import { beforeAll, describe, expect, it } from 'vitest';

import { type Detector, readQr, zxingDetector } from '@/lib/qr-scan';

// Browser types the ponyfill takes and returns, which Node lacks.
globalThis.ImageData ??= class {
  constructor(
    readonly data: Uint8ClampedArray,
    readonly width: number,
    readonly height: number,
  ) {}
} as unknown as typeof ImageData;
globalThis.DOMRectReadOnly ??= class {
  constructor(
    readonly x = 0,
    readonly y = 0,
    readonly width = 0,
    readonly height = 0,
  ) {}
} as unknown as typeof DOMRectReadOnly;

let detector: Detector;
beforeAll(async () => {
  // Node can't fetch a file path, so the WebAssembly is passed in directly.
  const wasm = readFileSync(createRequire(import.meta.url).resolve('zxing-wasm/reader/zxing_reader.wasm'));
  detector = await zxingDetector({ wasmBinary: wasm.buffer.slice(wasm.byteOffset, wasm.byteOffset + wasm.byteLength) });
});

/** Renders a QR code as RGBA pixels, black on white, with the standard quiet zone. */
function render(text: string, scale = 6): ImageData {
  const qr = qrcode(0, 'M');
  qr.addData(text);
  qr.make();
  const modules = qr.getModuleCount();
  const size = (modules + 8) * scale;
  const data = new Uint8ClampedArray(size * size * 4).fill(255);
  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      const row = Math.floor(y / scale) - 4;
      const col = Math.floor(x / scale) - 4;
      if (row >= 0 && col >= 0 && row < modules && col < modules && qr.isDark(row, col)) {
        const i = (y * size + x) * 4;
        data[i] = data[i + 1] = data[i + 2] = 0;
      }
    }
  }
  return new ImageData(data, size, size);
}

describe('QR decoding', () => {
  it('reads back a pairing code', async () => {
    const code = 'Ab3d-Ef6g-Hj8k-Mn2p-Qr4s';
    expect(await readQr(detector, render(code))).toBe(code);
  });

  it('returns null when there is no code', async () => {
    const blank = new ImageData(new Uint8ClampedArray(200 * 200 * 4).fill(255), 200, 200);
    expect(await readQr(detector, blank)).toBeNull();
  });
});
