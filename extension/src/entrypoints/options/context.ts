import { createContext } from 'preact';
import { useContext } from 'preact/hooks';

import type { SignedInStatus } from '@/lib/messages';
import type { OptionalPermission } from '@/lib/optional-permissions';

export type Screen =
  | { name: 'signIn' }
  | { name: 'pair' }
  | { name: 'recover' }
  | { name: 'recoveryKey'; recoveryKey: string }
  | { name: 'signedIn'; status: SignedInStatus };

export interface AppState {
  /** Asks the background where things stand and shows the matching screen. */
  refresh: () => Promise<void>;
  go: (screen: Screen) => void;
  /**
   * History and bookmarks, where this browser can sync them. Known before the first draw, since
   * permission prompts must be requested synchronously inside a click.
   */
  optionalCollections: ReadonlySet<OptionalPermission>;
  /** Servers signed in to before, most recent first; undefined until read. */
  knownServers: string[] | undefined;
}

export const AppContext = createContext<AppState>(null!);
export const useApp = () => useContext(AppContext);
