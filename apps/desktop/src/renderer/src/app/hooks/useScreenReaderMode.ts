import { useLayoutEffect } from "react";

import { SCREEN_READER_MODE_ATTRIBUTE } from "#renderer/lib/reduced-motion.js";
import { effectiveSettings } from "#renderer/services/machine-settings/snapshot.js";
import type { MachineSettingsStore } from "#renderer/services/machine-settings/store.js";
import type { OpenWindows } from "#renderer/services/window/open-windows.js";

/** Apply the machine's screen reader preference to existing windows and to each one as it opens. */
export function useScreenReaderMode(
  settings: MachineSettingsStore | undefined,
  openWindows: OpenWindows,
): void {
  useLayoutEffect(() => {
    if (settings === undefined) return;
    const store = settings;
    let applied: boolean | undefined;
    let stopApplying: (() => void) | undefined;
    function update(): void {
      const enabled = effectiveSettings(store.snapshot()).screenReaderMode;
      if (enabled === applied) {
        return;
      }
      applied = enabled;
      const prepare = (target: Document): void => {
        target.documentElement.toggleAttribute(SCREEN_READER_MODE_ATTRIBUTE, enabled);
      };
      stopApplying?.();
      prepare(document);
      stopApplying = openWindows.prepareEveryDocument(prepare);
    }
    const stopHearing = store.subscribe(update);
    update();
    return () => {
      stopHearing();
      stopApplying?.();
      document.documentElement.removeAttribute(SCREEN_READER_MODE_ATTRIBUTE);
    };
  }, [settings, openWindows]);
}
