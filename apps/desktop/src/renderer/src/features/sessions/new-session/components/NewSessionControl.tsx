import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { NEW_SESSION_COMMAND } from "#renderer/registries/commands/groups.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import type { NewSessionControlProps } from "../control-contract.js";
import { useNewSessionPick } from "../hooks/useNewSessionPick.js";
import { NewSessionChoices } from "./NewSessionChoices.js";
import "./NewSessionControl.css";

/** New session opens a picker. The draft's first send creates the session. */
export function NewSessionControl(props: NewSessionControlProps): React.JSX.Element {
  const picker = useNewSessionPick(props.frameStore);
  return (
    <div className="meridian-new-session">
      <button
        ref={picker.openButtonRef}
        type="button"
        className="meridian-new-session__open"
        aria-expanded={picker.isOpen}
        onClick={picker.toggle}
      >
        <Glyph name="plus" size={GLYPH_SIZE_CHROME} />
        {NEW_SESSION_COMMAND.title}
      </button>
      {picker.isOpen ? <NewSessionChoices {...props} firstRowRef={picker.firstRowRef} /> : null}
    </div>
  );
}
