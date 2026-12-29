import { useEffect, useRef } from "react";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { createProviderAccountRead } from "#renderer/services/provider-accounts/reading.js";

/**
 * Keep the shared account list current after the first Providers visit. Only the
 * visible page refreshes on focus, probes installations or reads detailed usage.
 */
export function useSettingsAccountList(bridge: PlatformBridge, opened: boolean): void {
  const clock = useBridgeClock();
  const release = useRef<(() => void) | undefined>(undefined);
  useEffect(() => {
    return () => {
      release.current?.();
      release.current = undefined;
    };
  }, [bridge, clock]);
  useEffect(() => {
    if (opened)
      release.current ??= createProviderAccountRead(bridge, clock).feed.watch(() => undefined);
  }, [bridge, clock, opened]);
}
