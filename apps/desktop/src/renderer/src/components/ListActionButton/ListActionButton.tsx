import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { GLYPH_SIZE_CHROME, type GlyphName } from "#renderer/styles/glyphs.js";
import "./ListActionButton.css";

/** An icon action in a list header, with the same name on hover and for screen readers. */
export function ListActionButton(props: {
  readonly label: string;
  readonly glyph: GlyphName;
  readonly onClick: () => void;
}): React.JSX.Element {
  return (
    <HoverLabel text={props.label} textRole="name">
      <button type="button" className="meridian-list-action" onClick={props.onClick}>
        <Glyph name={props.glyph} size={GLYPH_SIZE_CHROME} />
      </button>
    </HoverLabel>
  );
}
