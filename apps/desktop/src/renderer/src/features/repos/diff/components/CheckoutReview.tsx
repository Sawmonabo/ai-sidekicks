import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { ShipStrip } from "../../acts/components/ShipStrip.js";
import { createComparisonRead } from "../read-model.js";
import { ComparisonChanges } from "./ComparisonChanges.js";

/** The working folder's changes, including a comparison that a composer command already read. */
export function CheckoutReview({
  bridge,
  session,
}: {
  readonly bridge: PlatformBridge;
  readonly session: SessionStore;
}): React.JSX.Element {
  const clock = useClock();
  const { state, read } = useWindowTriggeredRead(
    bridge.transportReconnect,
    session,
    undefined,
    () =>
      createComparisonRead(
        bridge,
        clock,
        {
          scope: "changes",
          sessionId: heldIdAsWireId<SessionId>(session.sessionId),
        },
        session.composerRequests,
      ),
  );
  return (
    <div className="meridian-diff-pane">
      <ComparisonChanges
        state={state}
        readAgain={() => read.refresh("user-request")}
        empty="nothing to review"
      />
      <ShipStrip key={session.sessionId} bridge={bridge} session={session} />
    </div>
  );
}
