import "./SessionsScreen.css";

import { BoundChordHint } from "#renderer/components/ChordHint/ChordHint.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { LogoMark } from "#renderer/components/LogoMark/LogoMark.js";
import { MissingTargetLine } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import { NEW_SESSION_COMMAND } from "#renderer/registries/commands/groups.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useGoneSessionRaise } from "#renderer/store/window/hooks/useGoneSessionRaise.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** The window whose empty session view may have a missing destination to report. */
export interface SessionsScreenProps {
  readonly frameStore: WindowStore;
}

/** Offer the first session only after the directory has confirmed there are none. */
export function SessionsScreen(props: SessionsScreenProps): React.JSX.Element {
  const { directory } = useAttention();
  const raise = useGoneSessionRaise(props.frameStore);
  return (
    <section className="meridian-sessions" aria-label="Sessions">
      <LogoMark />
      {raise !== undefined ? (
        <MissingTargetLine target={raise.target} raisedKey={raise.raisedKey} />
      ) : directory.status === "served" && directory.sessions.length === 0 ? (
        <button
          type="button"
          className="meridian-sessions__start meridian-action-button meridian-action-button--raised"
          onClick={() => props.frameStore.toggleNewSessionPicker()}
        >
          <Glyph name="plus" />
          {NEW_SESSION_COMMAND.title}
          <BoundChordHint commandId={NEW_SESSION_COMMAND.id} />
        </button>
      ) : null}
    </section>
  );
}
