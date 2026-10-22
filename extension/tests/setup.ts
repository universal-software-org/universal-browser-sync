import { readFileSync } from 'node:fs';
import path from 'node:path';
import 'fake-indexeddb/auto';
import { beforeAll, beforeEach } from 'vitest';
import { fakeBrowser } from 'wxt/testing/fake-browser';

import { initCrypto } from '@/crypto';

beforeAll(async () => {
  await initCrypto(readFileSync(path.resolve(import.meta.dirname, '../public/ubs_wasm_bg.wasm')));
});

beforeEach(() => {
  fakeBrowser.reset();
});
