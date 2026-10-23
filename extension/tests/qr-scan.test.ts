import qrcode from 'qrcode-generator';
import { describe, expect, it } from 'vitest';

import { decodeQr } from '@/lib/qr-scan';

/** Renders a QR code as RGBA pixels, black on white, with the standard quiet zone. */
function render(text: string, scale = 6): { data: Uint8ClampedArray; size: number } {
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
  return { data, size };
}

describe('QR decoding', () => {
  it('reads back a pairing code', () => {
    const code = 'Ab3d-Ef6g-Hj8k-Mn2p-Qr4s';
    const { data, size } = render(code);
    expect(decodeQr(data, size, size)).toBe(code);
  });

  it('returns null when there is no code', () => {
    const blank = new Uint8ClampedArray(200 * 200 * 4).fill(255);
    expect(decodeQr(blank, 200, 200)).toBeNull();
  });
});
