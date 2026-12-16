import { useEffect, useMemo, useState } from "react";
import type { PreviewPicture, PreviewPaneAction } from "#shared/preview.js";
import type { ScheduledHandle } from "#renderer/lib/clock.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { PaneGeometrySample } from "../geometry/pane.js";

/** Hold one still while the pane moves. A quiet frame ends the hold even if capture is pending. */
export function usePageMotion(
  act: Act,
  failure: () => void,
): {
  readonly moved: (sample: PaneGeometrySample) => void;
  readonly picture: PreviewPicture | undefined;
} {
  const clock = useClock();
  const [held, setHeld] = useState<{ owner: Act; picture: PreviewPicture }>();
  const motion = useMemo(() => {
    let revision = 0;
    let quiet: ScheduledHandle | undefined;
    let visible = false;
    function stop(): void {
      if (quiet === undefined) return;
      revision++;
      clock.cancel(quiet);
      quiet = undefined;
      void act("resumeMotion").catch(failure);
    }
    function moved(sample: PaneGeometrySample): void {
      const wasVisible = visible;
      visible = sample.visible;
      if (
        !wasVisible ||
        !visible ||
        sample.reason === "attach" ||
        sample.reason === "overlay-change" ||
        sample.reason === "theme-change"
      )
        return;
      if (quiet === undefined) {
        const ticket = ++revision;
        void act("motion").then((picture) => {
          if (picture && revision === ticket) setHeld({ owner: act, picture });
        }, failure);
      } else clock.cancel(quiet);
      // The geometry publisher itself writes on a frame. Leave that frame free to replace this one.
      quiet = clock.scheduleFrame(() => {
        quiet = clock.scheduleFrame(() => {
          stop();
          setHeld(undefined);
        });
      });
    }
    return { moved, stop };
  }, [act, clock, failure]);
  useEffect(() => motion.stop, [motion]);
  return { moved: motion.moved, picture: held?.owner === act ? held.picture : undefined };
}

type Act = (action: PreviewPaneAction["action"]) => Promise<PreviewPicture | undefined>;
