// Why main could not save the color scheme in force, heard while the Appearance page is open. Main
// holds the failure until a later save succeeds and pushes it with what it paints, so a page opened
// after a failed pick, from the tiles or the View menu, reads it as well; a failure already there at
// the page's first delivery stands, and only a later one is news.

import { useEffect, useState } from "react";

import {
  AppearanceClient,
  type AppearanceMembers,
} from "#renderer/services/window/appearance-client.js";
import type { SchemeSaveFailure } from "#shared/appearance.js";

/** Why the scheme in force was not saved, and whether it was already so when the page opened. */
export interface SchemeSaveFailureReading {
  /** As main last pushed it; `null` while none failed. */
  readonly failure: SchemeSaveFailure | null;
  /** Whether this failure was main's first delivery to the page, drawn but not said. */
  readonly isStanding: boolean;
}

/** Why the scheme in force was not saved, as main last pushed it while the page is open. */
export function useSchemeSaveFailure(members: AppearanceMembers): SchemeSaveFailureReading {
  const [reading, setReading] = useState<SchemeSaveFailureReading & { hasHeard: boolean }>({
    failure: null,
    isStanding: false,
    hasHeard: false,
  });
  useEffect(() => {
    const client = new AppearanceClient(members);
    const stopHearing = client.subscribe((painted) => {
      const failure = painted.schemeSaveFailure;
      setReading((previous) => ({
        failure,
        isStanding: previous.hasHeard ? previous.isStanding && previous.failure === failure : true,
        hasHeard: true,
      }));
    });
    return () => {
      stopHearing();
      client.close();
    };
  }, [members]);
  return reading;
}
