import { useContext, type ReactNode } from "react";
import { createPortal } from "react-dom";

import { GLYPH_SIZE_ROW, type GlyphName } from "#renderer/styles/glyphs.js";
import { Glyph } from "../Glyph/Glyph.js";
import { ComposerChipOverflow } from "./context.js";

/** Give a value its control name in overflow, keeping its natural width in the measured strip. */
export function ComposerChip(props: {
  readonly name: string;
  readonly value: ReactNode;
  readonly icon: GlyphName;
  readonly hasMenu?: boolean;
  readonly children: (content: ReactNode) => React.JSX.Element;
}): React.JSX.Element {
  const overflow = useContext(ComposerChipOverflow);
  const face = (
    <>
      <Glyph name={props.icon} size={GLYPH_SIZE_ROW} />
      {props.value}
      {props.hasMenu ? <Glyph name="chevron-down" size={GLYPH_SIZE_ROW} /> : null}
    </>
  );
  if (overflow === null) return props.children(face);
  return (
    <>
      <span className="meridian-composer-chip">{face}</span>
      {createPortal(
        props.children(
          <>
            <span className="meridian-composer-chip__name">{props.name}</span>
            <span className="meridian-composer-chip__value">{props.value}</span>
          </>,
        ),
        overflow,
      )}
    </>
  );
}
