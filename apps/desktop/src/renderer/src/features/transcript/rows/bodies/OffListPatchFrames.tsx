import { useSyncExternalStore } from "react";
import { MeasuringFrames } from "#renderer/components/MeasuringFrames/MeasuringFrames.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { inlineCardRegistry } from "#renderer/registries/inline-cards/registry.js";
import type { HeldValues } from "#renderer/store/session/held-values.js";
import { ToolLine } from "../ToolLine.js";
import type { OffListPatches } from "../off-list-patches.js";

/** Measure an intermediate tool's changes in the same column and type as the visible row. */
export function OffListPatchFrames(props: {
  readonly offList: OffListPatches;
  readonly held: HeldValues;
}): React.JSX.Element | null {
  const { offList, held } = props;
  const view = useOwnerWindow();
  const frames = useSyncExternalStore(offList.subscribe, offList.read);
  if (!frames.length) return null;
  return (
    <MeasuringFrames ownerDocument={view.document}>
      {frames.map(({ key, location, rowWidthPx, measurement, heading, inRun }) => (
        <div key={key} style={{ width: rowWidthPx }}>
          <div className={inRun ? "meridian-transcript-run-member" : undefined}>
            <ToolLine
              word={heading.word}
              family={heading.family}
              server={heading.server}
              subject={
                <>
                  {heading.argument}
                  {heading.cell && <Chip label={heading.cell} mono />}
                </>
              }
              elapsed={heading.elapsed}
              failed={heading.failed}
              open
            >
              {inlineCardRegistry.render(
                {
                  ...location,
                  kind: "patches",
                  held,
                  open: true,
                  measurement,
                  renderChanges: (body) => <>{body}</>,
                },
                location.rowId,
              )}
            </ToolLine>
          </div>
        </div>
      ))}
    </MeasuringFrames>
  );
}
