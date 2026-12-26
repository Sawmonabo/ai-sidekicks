import type {
  McpResourceListResponse,
  SessionMcpResource,
  SessionMcpServer,
} from "@ai-sidekicks/contracts/session/controls/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";

/** Read only the expanded server. A partial listing remains usable during automatic retries. */
export function ResourceList({
  bridge,
  sessionId,
  serverName,
  select,
}: {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly serverName: SessionMcpServer["serverName"];
  readonly select: (resource: SessionMcpResource) => void;
}): React.JSX.Element {
  const clock = useClock();
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    JSON.stringify([sessionId, serverName]),
    () =>
      new PushDrivenRead<McpResourceListResponse>({
        clock,
        origin: "mcp.resource.list",
        read: async (signal) =>
          unwrapDaemonReply(
            await callDaemon(bridge, "mcp.resource.list", { sessionId, serverName }, { signal }),
          ),
        subscribe: () => () => undefined,
        shouldRetryFailedReads: true,
        isPartlyFailed: (answer) => !answer.complete,
      }),
  );
  if (state.kind === "not-loaded")
    return <LoadingNotice title="Loading…" placement="block" clock={clock} />;
  const retry = state.retryStanding === "spent" ? () => read.refresh("user-request") : undefined;
  if (state.kind === "failed") {
    const { refusal } = state;
    return (
      <InlineRefusal
        code={refusal.code}
        detail={
          refusal.code === "mcp.server.notRunning" ? refusal.detail : "Couldn't load resources"
        }
        onTryAgain={retry}
        isQuiet
      />
    );
  }
  const { resources, complete } = state.value;
  return (
    <>
      {resources.length > 0 ? (
        <ul className="meridian-composer-tool-servers__list" aria-label={serverName}>
          {resources.map((resource, index) => (
            <li key={index}>
              <button
                type="button"
                className="meridian-clickable-word"
                onClick={() => select(resource)}
              >
                {resource.name}
              </button>
            </li>
          ))}
        </ul>
      ) : complete ? (
        <p className="meridian-composer-tool-servers__empty">No resources</p>
      ) : null}
      {!complete && (
        <InlineRefusal
          code="incomplete-list"
          detail="Couldn't load all resources"
          isQuiet
          onTryAgain={retry}
        />
      )}
    </>
  );
}
