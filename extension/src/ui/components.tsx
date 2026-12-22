// Small pieces shared by the popup and the settings page. Text always goes in as JSX children,
// which Preact sets as text, never as HTML: tab titles from other devices are untrusted.
import type { ComponentChildren } from 'preact';
import { useEffect, useRef, useState } from 'preact/hooks';

import { signOutNoticeItem, updateNoticeItem } from '@/lib/page-state';

import { useStorageItem } from './hooks';

/** The extension's name with its icon on the left. */
export function BrandTitle() {
  // The 32px file is shown at 20px so it stays sharp on high-density screens.
  return (
    <h1 class="brand">
      <img src="/icon/32.png" alt="" width={20} height={20} />
      Universal Browser Sync
    </h1>
  );
}

/** Says why this device is signed out, when that happened elsewhere; cleared at the next sign-in. */
export function SignOutNotice() {
  const notice = useStorageItem(signOutNoticeItem);
  if (!notice) return null;
  return (
    <p class="notice" role="status">
      This device was signed out because it was removed from the account on another device, or the account was deleted.
      Sign in again to keep syncing.
    </p>
  );
}

/** Tells the user when the extension or the server is out of date with the other. */
export function UpdateNotice() {
  const notice = useStorageItem(updateNoticeItem);
  if (!notice) return null;
  return (
    <p class="notice" role="status">
      {notice === 'client'
        ? 'This extension is out of date. Update the extension to keep syncing with this server.'
        : 'Your sync server is out of date. Update the server for the latest sync improvements.'}
    </p>
  );
}

/** A tab bar; `selected` is the current tab's id. */
export function Tabs<T extends string>(props: {
  tabs: readonly (readonly [T, string])[];
  selected: T;
  onSelect: (id: T) => void;
}) {
  return (
    <div class="mode-tabs" role="tablist">
      {props.tabs.map(([id, label]) => (
        <button
          key={id}
          type="button"
          role="tab"
          aria-selected={id === props.selected}
          class={id === props.selected ? 'mode-tab active' : 'mode-tab'}
          onClick={() => props.onSelect(id)}
        >
          {label}
        </button>
      ))}
    </div>
  );
}

/**
 * A form whose controls are all disabled while `busy`. `onSubmit` runs inside the submit event,
 * so it can still ask for a permission (which needs the user's click) before awaiting anything.
 */
export function Form(props: { busy: boolean; onSubmit: () => void; children: ComponentChildren }) {
  return (
    <form
      onSubmit={(e) => {
        e.preventDefault();
        props.onSubmit();
      }}
    >
      <fieldset class="plain" disabled={props.busy}>
        {props.children}
      </fieldset>
    </form>
  );
}

/** A Copy button that reacts: "Copied ✓" for a moment, or says so when the browser refuses. */
export function CopyButton({ text }: { text: string }) {
  const [flash, setFlash] = useState<{ label: string; class: string }>();
  const reset = useRef<ReturnType<typeof setTimeout>>(undefined);
  useEffect(() => () => clearTimeout(reset.current), []);
  const show = (label: string, className: string) => {
    clearTimeout(reset.current);
    setFlash({ label, class: className });
    reset.current = setTimeout(() => setFlash(undefined), 2000);
  };
  return (
    <button
      type="button"
      aria-live="polite"
      class={flash?.class ?? ''}
      onClick={() =>
        void navigator.clipboard.writeText(text).then(
          () => show('Copied ✓', 'copied'),
          () => show('Copy failed: select the text and copy it', 'copy-failed'),
        )
      }
    >
      {flash?.label ?? 'Copy'}
    </button>
  );
}
