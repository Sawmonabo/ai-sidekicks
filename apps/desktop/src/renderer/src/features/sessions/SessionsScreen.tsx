import "./SessionsScreen.css";

import { LogoMark } from "#renderer/components/LogoMark/LogoMark.js";
import { MissingTargetLine } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import { useGoneSessionRaise } from "#renderer/store/window/hooks/useGoneSessionRaise.js";
import type { WindowStore } from "#renderer/store/window/store.js";

/** The window whose empty session view may have a missing destination to report. */
export interface SessionsScreenProps {
  readonly frameStore: WindowStore;
}

/** An empty view shows only the app mark and any missing destination below it. */
export function SessionsScreen(props: SessionsScreenProps): React.JSX.Element {
  const raise = useGoneSessionRaise(props.frameStore);
  return (
    <section className="meridian-sessions" aria-label="Sessions">
      <LogoMark />
      {raise === undefined ? null : (
        <MissingTargetLine target={raise.target} raisedKey={raise.raisedKey} />
      )}
    </section>
  );
}
