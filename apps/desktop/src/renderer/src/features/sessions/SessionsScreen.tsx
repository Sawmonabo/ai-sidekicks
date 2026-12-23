import "./SessionsScreen.css";

import { LogoMark } from "#renderer/components/LogoMark/LogoMark.js";
import { MissingTargetLine } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import { NEW_SESSION_COMMAND } from "#renderer/registries/commands/groups.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useGoneSessionRaise } from "#renderer/store/window/hooks/useGoneSessionRaise.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { NewSessionChoices } from "./new-session/components/NewSessionChoices.js";

/** Offer the first session only after the directory has confirmed there are none. */
export function SessionsScreen(
  props: Pick<ScreenContext, "frameStore" | "bridge">,
): React.JSX.Element {
  const destinations = useSessionDestinations();
  const { directory } = useAttention();
  const pickerOpen = useWindowStore(
    props.frameStore,
    (state) => state.newSessionPicker !== undefined,
  );
  const raise = useGoneSessionRaise(props.frameStore);
  return (
    <section className="meridian-sessions" aria-label="Sessions">
      <LogoMark />
      {raise !== undefined ? (
        <MissingTargetLine target={raise.target} raisedKey={raise.raisedKey} />
      ) : !pickerOpen && directory.status === "served" && directory.sessions.length === 0 ? (
        <>
          <h1 className="meridian-sessions__title">{NEW_SESSION_COMMAND.title}</h1>
          <NewSessionChoices
            frameStore={props.frameStore}
            bridge={props.bridge}
            destinations={destinations}
          />
        </>
      ) : null}
    </section>
  );
}
