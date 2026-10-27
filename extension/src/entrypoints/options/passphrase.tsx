// How hard a new passphrase is to guess. Someone holding a copy of the server can test guesses
// offline against the wrapped account key, at one Argon2id run (64 MiB) per guess, so a new
// passphrase must be long and varied and must not contain the login or server name. This is a rule
// of thumb, not an estimate: there's no word list, so "Password1234!" passes.

export const MIN_PASSPHRASE = 12;
/** Long enough to pass without mixing kinds of characters: a few words. */
const LONG_PASSPHRASE = 16;
const MIN_DISTINCT = 8;
const MIN_KINDS = 3;

export interface Strength {
  strong: boolean;
  /** What to change, when it isn't strong. */
  advice: string;
}

const KINDS = [/[a-z]/, /[A-Z]/, /[0-9]/, /[^a-zA-Z0-9]/];

/** `related`: values an attacker would try first for this account, such as the login. */
export function passphraseStrength(typed: string, related: string[] = []): Strength {
  // Judged as it is hashed: the KDF normalizes to NFKC first.
  const passphrase = typed.normalize('NFKC');
  if (passphrase.length < MIN_PASSPHRASE) {
    return { strong: false, advice: `Use at least ${MIN_PASSPHRASE} characters.` };
  }
  if (new Set(passphrase).size < MIN_DISTINCT) {
    return { strong: false, advice: 'Repeated characters are easy to guess.' };
  }
  const lower = passphrase.toLowerCase();
  const word = related.flatMap(relatedWords).find((w) => lower.includes(w));
  if (word) return { strong: false, advice: `Leave out “${word}”: it’s part of your login or server.` };
  const kinds = KINDS.filter((k) => k.test(passphrase)).length;
  if (passphrase.length < LONG_PASSPHRASE && kinds < MIN_KINDS) {
    return {
      strong: false,
      advice: `Use ${LONG_PASSPHRASE} or more characters, or mix in capitals, digits or symbols.`,
    };
  }
  return { strong: true, advice: '' };
}

/** The parts of the login and server someone would guess. */
function relatedWords(value: string): string[] {
  const ignored = new Set(['http', 'https', 'www', 'com', 'net', 'org']);
  return value
    .toLowerCase()
    .split(/[^a-z0-9]+/)
    .filter((p) => p.length >= 4 && !ignored.has(p));
}

export function checkNewPassphrase(passphrase: string, confirmation: string, related: string[] = []): void {
  const { strong, advice } = passphraseStrength(passphrase, related);
  if (!strong) throw new Error(`That passphrase is too easy to guess. ${advice}`);
  if (passphrase.normalize('NFKC') !== confirmation.normalize('NFKC')) throw new Error('Passphrases do not match');
}

/** A line under a new passphrase field that says, as it is typed, whether it is strong enough. */
export function PassphraseStrength({ passphrase, related = [] }: { passphrase: string; related?: string[] }) {
  if (!passphrase) {
    return (
      <p class="muted" aria-live="polite">
        Your passphrase encrypts everything before it leaves this browser. The server never sees it and cannot reset it.
        Four or more unrelated words work well.
      </p>
    );
  }
  const strength = passphraseStrength(passphrase, related);
  return (
    <p class={strength.strong ? 'muted' : 'error'} aria-live="polite">
      {strength.strong ? 'Strong enough.' : `Too easy to guess. ${strength.advice}`}
    </p>
  );
}
