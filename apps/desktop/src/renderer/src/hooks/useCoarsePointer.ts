import { useCallback, useMemo, useSyncExternalStore } from "react";

/** Follow the primary pointer of the window the person is using, independent of its width. */
export function useCoarsePointer(owner: Window): boolean {
  const pointer = useMemo(() => owner.matchMedia("(pointer: coarse)"), [owner]);
  const subscribe = useCallback(
    (notify: () => void) => {
      pointer.addEventListener("change", notify);
      return () => pointer.removeEventListener("change", notify);
    },
    [pointer],
  );
  return useSyncExternalStore(subscribe, () => pointer.matches);
}
