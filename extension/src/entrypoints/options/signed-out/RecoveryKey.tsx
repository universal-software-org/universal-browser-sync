import { CopyButton } from '@/ui/components';

import { useApp } from '../context';

export function RecoveryKey({ recoveryKey }: { recoveryKey: string }) {
  const { refresh } = useApp();
  return (
    <>
      <h1>Save your recovery key</h1>
      <p>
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
    </>
  );
}
