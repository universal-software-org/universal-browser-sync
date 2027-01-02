// Making a file name chosen by another device safe to save under.

/** Characters Windows, macOS or the browsers' download APIs refuse in a file name. */
// oxlint-disable-next-line no-control-regex
const UNSAFE_CHARS = /[\u0000-\u001f\u007f<>:"/\\|?*~]/g;
const RESERVED = /^(con|prn|aux|nul|com[0-9]|lpt[0-9])(\..*)?$/i;
const MAX_NAME = 120;

/**
 * A name another device chose, made safe to save under: no directories, no characters a file system or
 * the downloads API refuses, no leading dots (hidden files) or trailing dots and spaces (which
 * Windows drops), no reserved device names, and not too long, keeping the extension.
 */
export function sanitizeFilename(name: string): string {
  // A name with a path keeps its last part. Strip Unicode format/bidi characters (e.g. U+202E)
  // that can disguise file extensions.
  let clean = (name.split(/[/\\]/).pop() ?? '')
    .replace(/\p{Cf}/gu, '')
    .replace(UNSAFE_CHARS, '_')
    .replace(/^[.\s]+/, '')
    .replace(/[.\s]+$/, '');
  if (RESERVED.test(clean)) clean = `_${clean}`;
  if (clean.length > MAX_NAME) {
    const dot = clean.lastIndexOf('.');
    const ext = dot > 0 && clean.length - dot <= 16 ? clean.slice(dot) : '';
    clean = clean.slice(0, MAX_NAME - ext.length) + ext;
  }
  return clean || 'file';
}
