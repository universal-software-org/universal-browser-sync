import { browser } from 'wxt/browser';

export const openSettings = () => void browser.runtime.openOptionsPage().then(() => window.close());

export const SettingsButton = () => <button onClick={openSettings}>Settings</button>;

/** Everything the first draw needs, asked for at once. */
