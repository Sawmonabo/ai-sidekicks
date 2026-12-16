import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { findSessionLead } from "#renderer/store/agents/list.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { providerNameOf } from "#renderer/store/providers/name.js";

/** Name a waiting provider change until the session's agent stream settles or replaces it. */
export function PendingProviderSwitch(props: {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
}): React.JSX.Element | null {
  const sections = useProviderSections();
  const lead = findSessionLead(
    useSessionAgentList(agentListFeedFor(props.bridge), props.sessionId),
  );
  const target = lead?.pendingSwitch?.pendingAxes.providerName;
  return target === undefined || target === lead?.binding.providerName ? null : (
    <span className="meridian-session-screen__status">
      switching to {providerNameOf(sections, target)}
    </span>
  );
}
