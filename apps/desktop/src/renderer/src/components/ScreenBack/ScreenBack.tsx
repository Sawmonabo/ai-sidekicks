import { Glyph } from "../Glyph/Glyph.js";
import "./ScreenBack.css";

/** Draw only on the visible detail level. The frame gives that level the rail's space. */
export function ScreenBack(props: {
  readonly ref?: React.Ref<HTMLButtonElement>;
  readonly label: string;
  readonly accessibleName: string;
  readonly onBack: () => void;
  readonly disabled?: boolean;
}): React.JSX.Element {
  return (
    <button
      ref={props.ref}
      type="button"
      disabled={props.disabled}
      className="meridian-screen-back meridian-clickable-word"
      aria-label={props.accessibleName}
      onClick={props.onBack}
    >
      <Glyph name="chevron-left" /> <span>{props.label}</span>
    </button>
  );
}
