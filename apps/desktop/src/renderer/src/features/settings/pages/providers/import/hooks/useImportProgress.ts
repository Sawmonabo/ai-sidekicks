import { useEffect, useState } from "react";

import type { ProviderImportProgress } from "@ai-sidekicks/contracts/provider/import";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ImportProgressReading, ImportProgressSubscribeCall } from "../progress.js";

/** One provider's import stream as read so far, and the act that opens it again. */
export interface ImportProgress {
  readonly reading: ImportProgressReading;
  /** Open the stream again after a refusal. */
  readonly reopen: () => void;
}

const NOTHING_SAID: ImportProgressReading = {
  status: "open",
  newest: undefined,
  replayed: undefined,
};

/** Keep the last result for the same provider through a reconnect until the service speaks. */
export function useImportProgress(
  subscribe: ImportProgressSubscribeCall,
  provider: ProviderId,
): ImportProgress {
  const [reading, setReading] = useState<ImportProgressReading>(NOTHING_SAID);
  const [openingOrdinal, setOpeningOrdinal] = useState(0);

  useEffect(() => {
    let replayed: ProviderImportProgress | undefined;
    const reopen = (): void => {
      replayed = undefined;
      setReading((previous) => ({
        status: "open",
        newest: previous.newest?.provider === provider ? previous.newest : undefined,
        replayed: undefined,
      }));
    };
    reopen();
    return subscribe(
      { provider },
      (message) => {
        replayed ??= message;
        setReading({ status: "open", newest: message, replayed });
      },
      (refusal) => {
        if (refusal === undefined) {
          reopen();
        } else {
          setReading((previous) => ({ status: "failed", refusal, newest: previous.newest }));
        }
      },
    );
  }, [subscribe, provider, openingOrdinal]);

  return {
    reading,
    reopen: () => {
      setOpeningOrdinal((held) => held + 1);
    },
  };
}
