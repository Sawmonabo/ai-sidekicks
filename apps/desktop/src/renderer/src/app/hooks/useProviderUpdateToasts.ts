import { useEffect, useMemo } from "react";
import { attentionFeedFor } from "#renderer/services/daemon/attention.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useAttentionProjection } from "#renderer/store/attention/hooks/useAttentionProjection.js";
import type { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import type { ProviderSectionsState } from "#renderer/store/providers/sections.js";
import { ProviderUpdateNotices } from "../provider-update-notices.js";
import type { WindowStores } from "../window/stores.js";

/** Share the bell's projection even when the active window is a detached pane. */
export function useProviderUpdateToasts(
  bridge: PlatformBridge,
  canRead: boolean,
  providers: ProviderSectionsState,
  windows: WindowStores,
  persistence: UiStateStore,
): void {
  const reading = useAttentionProjection(attentionFeedFor(bridge), canRead);
  const notices = useMemo(
    () => new ProviderUpdateNotices(bridge, windows, persistence),
    [bridge, windows, persistence],
  );
  useEffect(() => {
    notices.open();
    return () => notices.close();
  }, [notices]);
  useEffect(() => {
    notices.sync(reading, providers);
  }, [notices, reading, providers]);
}
