// One glyph from the closed set in `styles/glyphs.ts`. The compiler normalizes the stroke,
// caps and joins. The sheet sizes the face and keeps the weight independent of the view box.
//
// A glyph with no `title` is decoration and hidden from assistive technology; one with a `title`
// is an image carrying that name, so an icon-only control cannot ship unlabeled.

import "./Glyph.css";

import type { GlyphName } from "#renderer/styles/glyphs.js";
import { GLYPH_ICONS } from "./icons.js";

/** Props for `Glyph`. */
export interface GlyphProps {
  readonly name: GlyphName;
  /** The glyph's accessible name. Omit when adjacent text already names it. */
  readonly title?: string;
}

/** Draws the face for `name`; `title` makes it an image with that accessible name. */
export function Glyph(props: GlyphProps): React.JSX.Element {
  const isLabeled = props.title !== undefined;
  const Face = GLYPH_ICONS[props.name];
  return (
    <Face
      className="meridian-glyph"
      role={isLabeled ? "img" : undefined}
      aria-label={props.title}
      aria-hidden={isLabeled ? undefined : true}
    />
  );
}
