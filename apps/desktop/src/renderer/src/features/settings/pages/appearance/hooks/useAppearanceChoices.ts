import { useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";

import type { AppearanceClient } from "#renderer/services/window/appearance-client.js";
import {
  DEFAULT_APPEARANCE_RECORD,
  type AppearanceRecord,
  type SchemeSaveFailure,
} from "#shared/appearance.js";

/** The applied record and the write refusals that belong under the page's controls. */
export interface AppearanceChoices {
  readonly record: AppearanceRecord;
  readonly schemeFailure: SchemeSaveFailure | null;
  readonly isStanding: boolean;
  readonly attempts: ReturnType<AppearanceClient["readAttempts"]>;
  readonly openingAttempts: ReturnType<AppearanceClient["readAttempts"]>;
  readonly previewWidth: (width: number) => void;
  readonly cancelPreview: () => void;
  readonly save: AppearanceClient["choose"];
}

/** Failures already present when the page opens are drawn without being announced. */
export function useAppearanceChoices(client: AppearanceClient): AppearanceChoices {
  const [reading, setReading] = useState(() => ({ painted: client.painted, isStanding: true }));
  const attempts = useSyncExternalStore(client.subscribeAttempts, client.readAttempts);
  const openingAttempts = useMemo(() => client.readAttempts(), [client]);
  const preview = useRef<(() => void) | undefined>(undefined);
  useLayoutEffect(() => {
    const unsubscribe = client.subscribe((painted) => {
      setReading((previous) => {
        if (previous.painted === painted) return previous;
        return {
          painted,
          isStanding:
            previous.painted === undefined ||
            (previous.isStanding &&
              previous.painted.schemeSaveFailure === painted.schemeSaveFailure),
        };
      });
    });
    return () => {
      unsubscribe();
      cancelPreview();
    };
  }, [client]);

  function cancelPreview(): void {
    preview.current?.();
    preview.current = undefined;
  }

  return {
    record: reading.painted?.record ?? DEFAULT_APPEARANCE_RECORD,
    schemeFailure: reading.painted?.schemeSaveFailure ?? null,
    isStanding: reading.isStanding,
    attempts,
    openingAttempts,
    previewWidth: (width) => {
      preview.current = client.previewTranscriptWidth(width);
    },
    cancelPreview,
    save: (member, value) => {
      if (member === "transcriptWidth") preview.current = undefined;
      return client.choose(member, value);
    },
  };
}
