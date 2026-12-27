import { Popover } from "@base-ui/react/popover";
import { useCallback, useRef, useState, type ReactNode } from "react";

import {
  ComposerChipOverflow,
  FoldedChipAnchor,
} from "#renderer/components/ComposerChip/context.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { OverlayFinalFocusContext } from "#renderer/components/OverlayPopups/final-focus.js";
import { OverlayPopoverPopup } from "#renderer/components/OverlayPopups/OverlayPopoverPopup.js";
import { draftLineIn, isCaretFreeFor } from "../draft-line/caret.js";
import { useChipOverflow } from "../hooks/useChipOverflow.js";

/** Keep each control and its subscription mounted even when its trigger moves into overflow. */
export function ComposerChips(props: { readonly children: ReactNode }): React.JSX.Element {
  const { space, row, isFolded, isOpen, setOpen } = useChipOverflow();
  const [overflow, setOverflow] = useState<HTMLDivElement | null>(null);
  const trigger = useRef<HTMLButtonElement>(null);
  const returnToDraft = useCallback((): HTMLTextAreaElement | false | null => {
    const region = space.current?.closest<HTMLElement>(".meridian-composer");
    return region && isCaretFreeFor(region) ? draftLineIn(region) : false;
  }, [space]);
  return (
    <OverlayFinalFocusContext value={returnToDraft}>
      <Popover.Root open={isOpen} onOpenChange={setOpen}>
        <div className="meridian-composer__chip-space" ref={space}>
          <div className="meridian-composer__chips" ref={row} inert={isFolded}>
            <ComposerChipOverflow.Provider value={isFolded ? overflow : null}>
              <FoldedChipAnchor value={isFolded && !isOpen ? trigger : undefined}>
                {props.children}
              </FoldedChipAnchor>
            </ComposerChipOverflow.Provider>
          </div>
          {isFolded ? (
            <>
              <HoverLabel text="Composer controls" textRole="name">
                <Popover.Trigger ref={trigger} className="meridian-composer-chip">
                  <Glyph name="more" />
                </Popover.Trigger>
              </HoverLabel>
              <OverlayPopoverPopup
                className="meridian-composer-popover meridian-composer__overflow"
                side="top"
                sideOffset={4}
              >
                <div ref={setOverflow} />
              </OverlayPopoverPopup>
            </>
          ) : null}
        </div>
      </Popover.Root>
    </OverlayFinalFocusContext>
  );
}
