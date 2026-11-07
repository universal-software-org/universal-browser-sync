// The longest titles and URLs each collection keeps, in one place: what a device writes is cut to these and what it reads from
// another device is cut again, so a hostile or newer peer cannot make a record unbounded.

/** Open tabs, history entries and tab commands. */
export const TAB_TITLE_MAX = 300;
export const TAB_URL_MAX = 4096;
export const TAB_FAVICON_URL_MAX = 512;
/** History entries share the tab title limit. */
export const HISTORY_TITLE_MAX = TAB_TITLE_MAX;
export const BOOKMARK_TITLE_MAX = 1024;
export const BOOKMARK_URL_MAX = 8192;
