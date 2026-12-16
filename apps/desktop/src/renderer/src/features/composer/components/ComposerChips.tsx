import { Popover } from "@base-ui/react/popover";
import { useState, type ReactNode } from "react";

import { ComposerChipOverflow } from "#renderer/components/ComposerChip/context.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { OverlayPopoverPopup } from "#renderer/components/OverlayPopups/OverlayPopoverPopup.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { useChipOverflow } from "../hooks/useChipOverflow.js";

/** Keep each control and its subscription mounted even when its trigger moves into overflow. */
export function ComposerChips(props: { readonly children: ReactNode }): React.JSX.Element {
  const { space, row, isFolded, isOpen, setOpen } = useChipOverflow();
  const [overflow, setOverflow] = useState<HTMLDivElement | null>(null);
  return (
    <Popover.Root open={isOpen} onOpenChange={setOpen}>
      <div className="meridian-composer__chip-space" ref={space}>
        <div className="meridian-composer__chips" ref={row} inert={isFolded}>
          <ComposerChipOverflow.Provider value={isFolded ? overflow : null}>
            {props.children}
          </ComposerChipOverflow.Provider>
        </div>
        {isFolded ? (
          <>
            <Popover.Trigger className="meridian-composer-chip" aria-label="Composer controls">
              <Glyph name="more" size={GLYPH_SIZE_CHROME} />
            </Popover.Trigger>
            <OverlayPopoverPopup className="meridian-composer__overflow" side="top">
              <div ref={setOverflow} />
            </OverlayPopoverPopup>
          </>
        ) : null}
      </div>
    </Popover.Root>
  );
}
