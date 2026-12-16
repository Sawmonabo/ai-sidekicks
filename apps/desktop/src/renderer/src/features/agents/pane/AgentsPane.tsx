// The Sidekicks pane body: the list view of what the session dispatched. It draws no heading of
// its own; the pane frame names the pane. Every prop the frame resolves is optional because a bare
// route resolves no session, so the body says when there is no session to read.

import "./AgentsPane.css";

import { useAgentsPaneModels } from "./hooks/useAgentsPaneModels.js";
import type { AgentsPaneCalls } from "../reads.js";
import type { PaneContextOf } from "#renderer/registries/panes/body-for-kind.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { ChildRunTree } from "./components/ChildRunTree.js";

/** What the body needs to read and stop one session's dispatched agents. */
export interface AgentsPaneProps {
  /** Absent where the mount could not resolve one. */
  readonly context?: PaneContextOf<"agents"> | undefined;
  readonly bridge?: PlatformBridge | undefined;
  /** Absent on a bare route, which both mount contexts admit. */
  readonly sessionStore?: SessionStore | undefined;
  /** The daemon calls the list makes. Held stable by the caller. */
  readonly calls: AgentsPaneCalls;
}

/** The Sidekicks pane body: the session's list view, or the line saying there is no session. */
export function AgentsPane(props: AgentsPaneProps): React.JSX.Element {
  const models = useAgentsPaneModels(props.bridge, props.sessionStore, props.calls);

  return (
    <div className="meridian-agents">
      {models === undefined || props.bridge === undefined ? (
        <Nothing kind="not-checked" placement="block" title="No session" />
      ) : (
        <ChildRunTree
          key={models.sessionId}
          context={props.context}
          models={models}
          bridge={props.bridge}
          stopAllChildRuns={props.calls.stopAllChildRuns}
        />
      )}
    </div>
  );
}
