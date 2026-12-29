import { useContext, useEffect, useState } from "react";

import { ReadVisibilityContext } from "#renderer/components/LoadingNotice/context.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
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
  starting: (reading: ImportProgressReading) => boolean,
): ImportProgress {
  const visible = useContext(ReadVisibilityContext);
  const { value: reading, publish: setReading } = useSubjectScopedState<ImportProgressReading>(
    subscribe,
    provider,
    () => NOTHING_SAID,
  );
  const [openingOrdinal, setOpeningOrdinal] = useState(0);
  const follow = visible || reading.newest?.kind === "progress" || starting(reading);

  useEffect(() => {
    if (!follow) return;
    let replayed: ProviderImportProgress | undefined;
    const reopen = (): void => {
      replayed = undefined;
      setReading((previous) =>
        previous.status === "open" && previous.replayed === undefined
          ? previous
          : {
              status: "open",
              newest: previous.newest,
              replayed: undefined,
            },
      );
    };
    reopen();
    return subscribe(
      { provider },
      (message) => {
        replayed ??= message;
        setReading({ status: "open", newest: message, replayed });
      },
      (refusal, standing) => {
        if (refusal === undefined) {
          reopen();
        } else {
          setReading((previous) => ({
            status: "failed",
            refusal,
            retrying: standing === "retrying",
            newest: previous.newest,
          }));
        }
      },
    );
  }, [subscribe, provider, openingOrdinal, setReading, follow]);

  return {
    reading,
    reopen: () => {
      if (reading.status === "failed" && !reading.retrying) setOpeningOrdinal((held) => held + 1);
    },
  };
}
