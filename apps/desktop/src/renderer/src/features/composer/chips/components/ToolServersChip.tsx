import { useBindComposerControls } from "#renderer/hooks/useComposerControls.js";
import { Popover } from "@base-ui/react/popover";
import { useContext, useState } from "react";

import type { SessionMcpServer } from "@ai-sidekicks/contracts/session/controls/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { ComposerChip } from "#renderer/components/ComposerChip/ComposerChip.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { OverlayPopoverPopup } from "#renderer/components/OverlayPopups/OverlayPopoverPopup.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { MCP_SERVER_STATUS_WORDS } from "#renderer/lib/mcp/server-status-words.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { useSessionMcpServers } from "../hooks/useSessionMcpServers.js";
import { ComposerLeadContext } from "../hooks/useComposerLead.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { updateSessionMcpServerEnabled } from "#renderer/services/daemon/session-mcp-servers.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useSessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import type { ComposerStaging } from "../../attachments/staging.js";
import { ResourceList } from "./ResourceList.js";
import { readToolServersChip } from "../tool-servers.js";

/** What the chip reads and where its link goes. */
export interface ToolServersChipProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly frameStore: WindowStore;
  readonly staging: ComposerStaging;
}

/** The tool-servers chip, always drawn. */
export function ToolServersChip(props: ToolServersChipProps): React.JSX.Element {
  const clock = useClock();
  const lead = useContext(ComposerLeadContext);
  const provider = lead?.lead?.binding.providerName;
  const aliases =
    provider !== undefined &&
    lead?.controls.sectionOf(provider).commandRoutes?.["mcp"] === "mcpAliases";
  const { frame, readAgain } = useSessionMcpServers(props.bridge, props.sessionId, clock);
  // A read's `Try again` can end in the same words; the press count says them again.
  const [readAgainCount, setReadAgainCount] = useState(0);
  const { value: isOpen, publish: setIsOpen } = useSubjectScopedState(
    props.bridge,
    props.sessionId,
    () => false,
  );
  const { value: expanded, publish: expand } = useSubjectScopedState<string | undefined>(
    props.staging,
    isOpen ? props.sessionId : undefined,
    () => undefined,
  );
  const { value: changes, publish: setChanges } = useSubjectScopedState<
    ReadonlyMap<string, SwitchChange>
  >(props.bridge, props.sessionId, () => new Map());
  const { session, project } = useSessionProject(
    sessionDirectoryFeedFor(props.bridge),
    projectListFeedFor(props.bridge),
    props.sessionId,
  );
  const chip = readToolServersChip(frame?.kind === "listed" ? frame.servers : []);
  const isProjectSwitch = frame?.kind === "listed" && frame.switchScope === "project";
  // A chat keeps its own switch; a project session's is the project's.
  const offPlace = session?.shape === "chat" ? "this chat" : project?.name;
  const setEnabled = async (serverName: string, enabled: boolean): Promise<boolean> => {
    if (changes.get(serverName)?.kind === "sending") return false;
    const request: SwitchChange = { kind: "sending" };
    setChanges((held) => new Map(held).set(serverName, request));
    const reply = await updateSessionMcpServerEnabled(
      props.bridge,
      props.sessionId,
      serverName,
      enabled,
    );
    setChanges((held) => {
      if (held.get(serverName) !== request) return held;
      const next = new Map(held);
      if (reply.status === "served") {
        next.delete(serverName);
      } else {
        const { refusal } = reply;
        const detail = refusedActWords(enabled ? "switch on" : "switch off", {
          ...refusal,
          providerFailureDetail: refusal.providerFailureDetail ?? refusal.cause,
        });
        next.set(serverName, { kind: "refused", enabled, detail });
      }
      return next;
    });
    if (!isOpen && reply.status === "refused") setIsOpen(true);
    return reply.status === "served";
  };
  useBindComposerControls({
    mcp: {
      empty: "No tool servers",
      press: (argument) => {
        if (argument !== "") return false;
        setIsOpen(true);
        return true;
      },
      choices: () =>
        frame?.kind === "listed" && frame.hasProviderReported
          ? frame.servers.flatMap((server) =>
              changes.get(server.serverName)?.kind === "sending"
                ? []
                : [true, false].map((enabled) => ({
                    name: (enabled ? "on " : "off ") + server.serverName,
                    aliases: aliases
                      ? [(enabled ? "enable " : "disable ") + server.serverName]
                      : [],
                    choose: () => setEnabled(server.serverName, enabled),
                  })),
            )
          : [],
    },
  });
  const row = (server: SessionMcpServer, isWorking: boolean): React.JSX.Element => {
    const { serverName } = server;
    const change = changes.get(serverName);
    const failure = server.enabled && server.status === "failed" ? server.reason : undefined;
    const canAttach = server.status === "connected" && server.enabled && change?.kind !== "sending";
    const showResources = canAttach && expanded === serverName;
    return (
      <li
        key={server.serverName}
        className={
          isWorking && server.enabled
            ? "meridian-composer-tool-server"
            : "meridian-composer-tool-server meridian-composer-tool-server--dim"
        }
      >
        <span className="meridian-composer-tool-server__name">{server.serverName}</span>
        {isWorking ? null : (
          <HoverLabel
            text={server.enabled && server.status === "needsAuth" ? server.reason : undefined}
            textRole="description"
          >
            <span className="meridian-composer-tool-server__state">
              {MCP_SERVER_STATUS_WORDS[server.status]}
            </span>
          </HoverLabel>
        )}
        {isWorking && (
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={!canAttach}
            aria-expanded={showResources}
            aria-label={`Attach a resource from ${serverName}`}
            onClick={() => expand(showResources ? undefined : serverName)}
          >
            Attach a resource…
          </button>
        )}
        <Switch
          checked={server.enabled}
          disabled={change?.kind === "sending"}
          label={server.serverName}
          onCheckedChange={(enabled) => {
            void setEnabled(server.serverName, enabled);
          }}
        />
        {failure !== undefined && (
          <span className="meridian-composer-tool-server__failure">{failure}</span>
        )}
        {showResources && (
          <div className="meridian-composer-tool-server__resources">
            <ResourceList
              bridge={props.bridge}
              sessionId={props.sessionId}
              serverName={serverName}
              select={(resource) => {
                props.staging.stageResource(serverName, resource);
                setIsOpen(false);
              }}
            />
          </div>
        )}
        {server.pendingUntilNextTurn ? (
          <span className="meridian-composer-tool-server__pending">Applies at the next turn</span>
        ) : null}
        {isProjectSwitch && !server.enabled && offPlace !== undefined ? (
          <span className="meridian-composer-tool-server__scope">Off in {offPlace}</span>
        ) : null}
        {change?.kind === "refused" && change.enabled !== server.enabled ? (
          <span className="meridian-composer-tool-server__failure">
            <InlineRefusal code="mcp-switch" detail={change.detail} attempt={change} isQuiet />
          </span>
        ) : null}
      </li>
    );
  };
  return (
    <Popover.Root
      open={isOpen}
      onOpenChange={(open) => {
        setIsOpen(open);
        if (!open) {
          setChanges((held) => new Map([...held].filter(([, item]) => item.kind === "sending")));
        }
      }}
    >
      <ComposerChip name="Tool servers" icon="plug" value={chip.label}>
        {(content) => (
          <Popover.Trigger className="meridian-composer-chip">{content}</Popover.Trigger>
        )}
      </ComposerChip>
      <OverlayPopoverPopup
        className="meridian-composer-popover meridian-composer-tool-servers"
        side="top"
        sideOffset={4}
      >
        {frame === undefined || (frame.kind === "listed" && !frame.hasProviderReported) ? (
          <LoadingNotice title="Loading…" placement="block" clock={clock} />
        ) : frame.kind === "lost" ? (
          <div className="meridian-composer-tool-servers__failed-read">
            <InlineRefusal
              code={frame.refusal.code}
              detail="Couldn't load tool servers"
              isQuiet
              onTryAgain={
                frame.retryStanding === "spent"
                  ? () => {
                      setReadAgainCount((count) => count + 1);
                      readAgain();
                    }
                  : undefined
              }
              attempt={readAgainCount}
            />
          </div>
        ) : chip.working.length === 0 && chip.notWorking.length === 0 ? (
          <p className="meridian-composer-tool-servers__empty">No tool servers on this session</p>
        ) : (
          <ul className="meridian-composer-tool-servers__list">
            {chip.working.map((server) => row(server, true))}
            {chip.working.length > 0 && chip.notWorking.length > 0 ? (
              <li role="separator" className="meridian-composer-tool-servers__rule" />
            ) : null}
            {chip.notWorking.map((server) => row(server, false))}
          </ul>
        )}
        <button
          type="button"
          className="meridian-clickable-word"
          onClick={() => {
            setIsOpen(false);
            props.frameStore.navigate({ kind: "settings", page: "mcp-servers" });
          }}
        >
          Manage in Settings
        </button>
      </OverlayPopoverPopup>
    </Popover.Root>
  );
}

type SwitchChange =
  | { readonly kind: "sending" }
  | { readonly kind: "refused"; readonly enabled: boolean; readonly detail: string };
