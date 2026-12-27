import '@/lib/ui.css';
import { render } from 'preact';

import { initCrypto } from '@/crypto';
import { isAndroid } from '@/lib/platform';

import { App } from './App';

void isAndroid().then((android) => document.documentElement.classList.toggle('android', android));
// The pairing-link and cell rules are ubs-wasm's (see lib/pairing-link.ts), so the page starts once it is loaded.
void initCrypto().then(() => render(<App />, document.querySelector<HTMLElement>('#app')!));
