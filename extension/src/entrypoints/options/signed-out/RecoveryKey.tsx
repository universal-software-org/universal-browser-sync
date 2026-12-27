import { CopyButton } from '@/ui/components';

import { useApp } from '../context';

export function RecoveryKey({ recoveryKey }: { recoveryKey: string }) {
  const { refresh } = useApp();
  return (
    <>
      <h2 class="screen-title">Save your recovery key</h2>
      <div class="card">
        <p class="muted">
          If you forget your passphrase, this key is the only way to get your data back. It is shown once. Store it
          somewhere safe, such as a password manager.
        </p>
        <div class="recovery">{recoveryKey}</div>
        <div class="row recovery-actions">
          <CopyButton text={recoveryKey} />
          <button class="primary" onClick={() => void refresh()}>
            I saved it
          </button>
        </div>
      </div>
    </>
  );
}
