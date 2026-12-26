import "./SessionsScreen.css";

import { LogoMark } from "#renderer/components/LogoMark/LogoMark.js";
import { MissingTargetLine } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import { NEW_SESSION_COMMAND } from "#renderer/registries/commands/groups.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { useSessionDestinations } from "#renderer/registries/screens/hooks/useSessionDestinations.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { projectOfSession } from "#renderer/store/projects/list.js";
import { isRetiredSession, lastSessionListing } from "#renderer/store/session/directory/state.js";
import { useGoneSessionRaise } from "#renderer/store/window/hooks/useGoneSessionRaise.js";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { NewSessionChoices } from "./new-session/components/NewSessionChoices.js";
import { isProjectListed } from "./rows/lifecycle.js";

/** Offer a new session when the directory has no active chats or projects. */
export function SessionsScreen(
  props: Pick<ScreenContext, "frameStore" | "bridge">,
): React.JSX.Element {
  const destinations = useSessionDestinations();
  const { directory } = useAttention();
  const listing = lastSessionListing(directory);
  const projects = useProjectList(projectListFeedFor(props.bridge), listing !== undefined);
  const hasNoActiveSessions =
    listing !== undefined &&
    listing.sessions.every(
      (row) =>
        isRetiredSession(row) || !isProjectListed(projectOfSession(projects, row, "lastListed")),
    );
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
      ) : !pickerOpen && hasNoActiveSessions ? (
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
