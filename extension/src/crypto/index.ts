// Loads the ubs-wasm module once per extension context (background, popup, options).
// The .wasm ships as a static file (copied to extension/public/ by `npm run wasm`)
// rather than a bundled asset, which Vite would inline as a data: URL.
import init from '../wasm/ubs_wasm.js';

export * from '../wasm/ubs_wasm.js';

let ready: Promise<void> | undefined;

/** `source` overrides where the module comes from; tests pass the bytes directly. */
export function initCrypto(source?: BufferSource): Promise<void> {
  ready ??= init({ module_or_path: source ?? browser.runtime.getURL('/ubs_wasm_bg.wasm') }).then(() => undefined);
  return ready;
}
