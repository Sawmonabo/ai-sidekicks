// The composer's toolbar: the chips and Attach its host hands in, and the context ring, drawn from
// the session's one context reading the composer follows, whether or not a run is addressed.

import { useSyncExternalStore } from "react";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import type { FollowedSessionContext } from "../followed-session-context.js";
import { ComposerMeterStrip } from "./ComposerMeterStrip.js";

/** What the toolbar draws: the session's reading, and its chips and Attach where it has them. */
export type ComposerToolbarProps = ComposerProps & {
  /** The session's followed context reading, which the ring draws. */
  readonly sessionContext: FollowedSessionContext;
  readonly boundPercent?: number | undefined;
  readonly chips?: React.ReactNode;
  readonly attach?: React.ReactNode;
};

/** The composer's toolbar: its chips, Attach, and how full the conversation is. */
export function ComposerToolbar(props: ComposerToolbarProps): React.JSX.Element {
  const { sessionContext } = props;
  const contextReading = useSyncExternalStore(
    sessionContext.subscribe,
    sessionContext.readNewest,
    sessionContext.readNewest,
  );

  return (
    <ComposerMeterStrip
      boundPercent={props.boundPercent}
      contextReading={contextReading}
      chips={props.chips}
      attach={props.attach}
    />
  );
}
