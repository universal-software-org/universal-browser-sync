import { AccountKey, initCrypto } from '@/crypto';

export default defineBackground(() => {
  // Milestone 1: prove the WASM crypto loads under each browser's MV3 CSP.
  // Replaced by the sync engine in milestone 3.
  void initCrypto().then(() => {
    const keys = AccountKey.generate().collection('tabs');
    const ct = keys.encrypt('self-test', 1, new TextEncoder().encode('ok'));
    const pt = new TextDecoder().decode(keys.decrypt('self-test', 1, ct));
    console.info(`[ubs] crypto self-test: ${pt}`);
  });

  browser.runtime.onMessage.addListener((message: unknown) => {
    if (message === 'ubs:ping') return initCrypto().then(() => 'crypto-ready');
    return undefined;
  });
});
