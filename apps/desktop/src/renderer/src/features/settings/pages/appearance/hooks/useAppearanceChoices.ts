import { useEffect, useRef, useState } from "react";

import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import type { AppearanceClient } from "#renderer/services/window/appearance-client.js";
import {
  DEFAULT_APPEARANCE_RECORD,
  type AppearanceChoice,
  type AppearanceRecord,
  type SchemeSaveFailure,
} from "#shared/appearance.js";

/** The applied record and the write refusals that belong under the page's controls. */
export interface AppearanceChoices {
  readonly record: AppearanceRecord;
  readonly schemeFailure: SchemeSaveFailure | null;
  readonly isStanding: boolean;
  readonly refusedChange: Change | undefined;
  readonly save: (change: Change) => Promise<void>;
}

/** A scheme failure already present when the page opens is drawn without being announced. */
export function useAppearanceChoices(client: AppearanceClient): AppearanceChoices {
  const [reading, setReading] = useState(() => ({ painted: client.painted, isStanding: true }));
  const [refusedChange, setRefusedChange] = useState<Change>();
  const latest = useRef<Change | undefined>(undefined);
  useEffect(
    () =>
      client.subscribe((painted) => {
        setReading((previous) => ({
          painted,
          isStanding:
            previous.painted === undefined ||
            (previous.isStanding &&
              previous.painted.schemeSaveFailure === painted.schemeSaveFailure),
        }));
      }),
    [client],
  );

  async function save(change: Change): Promise<void> {
    latest.current = change;
    setRefusedChange(undefined);
    try {
      await client.choose(change);
    } catch (failure) {
      recordRejectedRequest("settings/appearance", "appearance-choice-refused", failure);
      if (latest.current === change) {
        setRefusedChange(change);
      }
    }
  }

  return {
    record: reading.painted?.record ?? DEFAULT_APPEARANCE_RECORD,
    schemeFailure: reading.painted?.schemeSaveFailure ?? null,
    isStanding: reading.isStanding,
    refusedChange,
    save,
  };
}

// Main owns the scheme refusal, including one from the View menu.
type Change = Partial<Omit<AppearanceChoice, "scheme">>;
