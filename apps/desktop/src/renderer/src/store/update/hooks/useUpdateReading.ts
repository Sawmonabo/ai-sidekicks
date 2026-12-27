import { useCallback, useEffect, useMemo, useSyncExternalStore } from "react";

import type { Clock } from "#renderer/lib/clock.js";
import { UpdaterReadingHolder, type UpdaterCalls, type UpdateReading } from "../reading.js";

/** The shared updater reading and the act that reads it again after a failed read. */
export interface UpdateReadingBinding {
  readonly reading: UpdateReading;
  readonly readAgain: () => void;
}

/**
 * Bind the updater once for the app, even with no open window. The clock stamps failures.
 *
 * The holder is constructed in a `useMemo` keyed on the updater and opened in an
 * effect, never in a render body. The sequencing between the subscription and the
 * opening read is the holder's, not this hook's.
 */
export function useUpdateReading(updater: UpdaterCalls, clock: Clock): UpdateReadingBinding;
export function useUpdateReading(
  updater: UpdaterCalls | undefined,
  clock: Clock,
): UpdateReadingBinding | undefined;
export function useUpdateReading(
  updater: UpdaterCalls | undefined,
  clock: Clock,
): UpdateReadingBinding | undefined {
  const holder = useMemo(
    () => updater && new UpdaterReadingHolder(updater, clock),
    [updater, clock],
  );
  useEffect(() => {
    if (!holder) return;
    holder.open();
    return () => {
      holder.close();
    };
  }, [holder]);
  const subscribe = useCallback(
    (onStoreChange: () => void) => holder?.subscribe(onStoreChange) ?? unsubscribeIdle,
    [holder],
  );
  const read = useCallback(() => holder?.snapshot(), [holder]);
  const reading = useSyncExternalStore(subscribe, read, read)?.reading;
  const readAgain = useCallback(() => {
    holder?.readAgain();
  }, [holder]);
  return reading && { reading, readAgain };
}

function unsubscribeIdle(): void {
  return undefined;
}
