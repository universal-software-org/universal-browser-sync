import { browser } from 'wxt/browser';

import { Icon } from '@/ui/components';

export const openSettings = () => void browser.runtime.openOptionsPage().then(() => window.close());

export const SettingsButton = () => (
  <button type="button" class="icon-button" aria-label="Settings" title="Settings" onClick={openSettings}>
    <Icon name="settings" />
  </button>
);
