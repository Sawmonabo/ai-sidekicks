import { lazy, Suspense } from "react";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { WindowStore } from "#renderer/store/window/store.js";

const RestoreBackups = lazy(async () => {
  const [view] = await Promise.all([
    import("./pages/runtime/backups/RestoreBackups.js"),
    import("./settings-page.css"),
  ]);
  return { default: view.RestoreBackups };
});

/** Load the recovery controls only for a failed start. Keep the result after the cover closes. */
export function OfflineRestore(props: { readonly frameStore: WindowStore }): React.JSX.Element {
  const clock = useClock();
  return (
    <Suspense fallback={<LoadingNotice clock={clock} placement="inline" title="Loading…" />}>
      <RestoreBackups
        isConnected={false}
        onRestored={(words, keptParts) => {
          props.frameStore.showToast({
            title: words,
            ink: "settled",
            leaving: keptParts ? { kind: "close" } : { kind: "fade" },
          });
        }}
      />
    </Suspense>
  );
}
