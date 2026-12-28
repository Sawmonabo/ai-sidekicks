// The app's one provider store, read from the feed for as long as the caller is mounted.

import { useCallback, useMemo } from "react";

import { useSharedFeedState } from "../../hooks/useSharedFeedState.js";
import {
  ProviderSectionsStore,
  type ProviderSectionsFeed,
  type ProviderSectionsState,
} from "../sections.js";

/** The providers' sections as read, and a way to read them again after a failure. */
export interface ProviderSectionsReading {
  readonly state: ProviderSectionsState;
  /** A delivery can supersede the section while a control still has focus. */
  readonly isCurrent?: () => boolean;
  /** Join automatic retries or ask again on a press. The handle stops the wait. */
  readonly readAgain: ProviderSectionsStore["readAgain"];
}

/**
 * The providers' sections read from `feed`: `reading` until the list arrives, then the list as
 * each section leaves it. A replaced feed reads afresh.
 */
export function useProviderSectionsState(feed: ProviderSectionsFeed): ProviderSectionsReading {
  const store = useMemo(() => new ProviderSectionsStore(feed), [feed]);
  const state = useSharedFeedState(store, NOT_OPENED);
  const readAgain = useCallback<ProviderSectionsReading["readAgain"]>(
    (onStanding, automatic) => store.readAgain(onStanding, automatic),
    [store],
  );
  return useMemo(
    () => ({
      state,
      readAgain,
      isCurrent: () => state.status === "served" && store.state === state,
    }),
    [state, readAgain, store],
  );
}

/** What is read while no feed is open yet. */
const NOT_OPENED: ProviderSectionsState = { status: "reading" };
