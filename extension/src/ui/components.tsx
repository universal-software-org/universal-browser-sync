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
        : 'Your sync server is out of date. Update the server to keep syncing.'}
    </p>
  );
}

/** A tab bar; `selected` is the current tab's id. */
export function Tabs<T extends string>(props: {
  tabs: readonly (readonly [T, ComponentChildren])[];
  selected: T;
  onSelect: (id: T) => void;
  /** A switcher inside a tab's panel, rather than the page's own tabs. */
  segmented?: boolean;
}) {
  return (
    <div class={props.segmented ? 'mode-tabs segmented' : 'mode-tabs'} role="tablist">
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

const ICONS = {
  settings: (
    <>
      <circle cx="12" cy="12" r="3" />
      <path d="M19.4 15a1.7 1.7 0 0 0 .34 1.87l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.7 1.7 0 0 0-1.87-.34 1.7 1.7 0 0 0-1.03 1.56V21a2 2 0 1 1-4 0v-.09a1.7 1.7 0 0 0-1.11-1.56 1.7 1.7 0 0 0-1.87.34l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.7 1.7 0 0 0 .34-1.87 1.7 1.7 0 0 0-1.56-1.03H3a2 2 0 1 1 0-4h.09a1.7 1.7 0 0 0 1.56-1.11 1.7 1.7 0 0 0-.34-1.87l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.7 1.7 0 0 0 1.87.34H9a1.7 1.7 0 0 0 1-1.56V3a2 2 0 1 1 4 0v.09a1.7 1.7 0 0 0 1.03 1.56 1.7 1.7 0 0 0 1.87-.34l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.7 1.7 0 0 0-.34 1.87V9a1.7 1.7 0 0 0 1.56 1H21a2 2 0 1 1 0 4h-.09a1.7 1.7 0 0 0-1.51 1z" />
    </>
  ),
  lock: (
    <>
      <rect x="3" y="11" width="18" height="11" rx="2" />
      <path d="M7 11V7a5 5 0 0 1 10 0v4" />
    </>
  ),
  sync: (
    <>
      <path d="M21 12a9 9 0 1 1-2.64-6.36" />
      <polyline points="21 3 21 9 15 9" />
    </>
  ),
};

/** A decorative icon; the button around it carries the name. */
export function Icon({ name }: { name: keyof typeof ICONS }) {
  return (
    <svg
      width="16"
      height="16"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="2"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
    >
      {ICONS[name]}
    </svg>
  );
}

/** An action that takes a second click: the button, then the question with Confirm and Cancel in its place. */
export function ConfirmButton(props: {
  label: string;
  ariaLabel?: string;
  question: string;
  disabled?: boolean;
  onConfirm: () => void;
}) {
  const [asking, setAsking] = useState(false);
  const trigger = useRef<HTMLButtonElement>(null);
  const cancel = useRef<HTMLButtonElement>(null);
  // Focus follows the swap, starting on the harmless choice.
  const asked = useRef(false);
  useEffect(() => {
    if (asking) cancel.current?.focus();
    else if (asked.current) trigger.current?.focus();
    asked.current = asking;
  }, [asking]);
  if (!asking) {
    return (
      <button
        type="button"
        ref={trigger}
        class="danger"
        aria-label={props.ariaLabel}
        disabled={props.disabled}
        onClick={() => setAsking(true)}
      >
        {props.label}
      </button>
    );
  }
  return (
    <div class="confirm" role="group" onKeyDown={(e) => e.key === 'Escape' && setAsking(false)}>
      <span>{props.question}</span>
      <button
        type="button"
        class="danger"
        onClick={() => {
          setAsking(false);
          props.onConfirm();
        }}
      >
        Confirm
      </button>
      <button type="button" ref={cancel} onClick={() => setAsking(false)}>
        Cancel
      </button>
    </div>
  );
}
