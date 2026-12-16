import { useBindComposerControls } from "#renderer/hooks/useComposerControls.js";
import { Popover } from "@base-ui/react/popover";
import { useState } from "react";

import type { SessionMcpServer } from "@ai-sidekicks/contracts/session/controls/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { ComposerChip } from "#renderer/components/ComposerChip/ComposerChip.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { OverlayPopoverPopup } from "#renderer/components/OverlayPopups/OverlayPopoverPopup.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { MCP_SERVER_STATUS_WORDS } from "#renderer/lib/mcp-server-status-words.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { useSessionMcpServers } from "../hooks/useSessionMcpServers.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { updateSessionMcpServerEnabled } from "#renderer/services/daemon/session-mcp-servers.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useSessionProject } from "#renderer/store/projects/hooks/useSessionProject.js";
import { readToolServersChip } from "../tool-servers.js";

/** What the chip reads and where its link goes. */
export interface ToolServersChipProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly frameStore: WindowStore;
}

/** The tool-servers chip, always drawn. */
export function ToolServersChip(props: ToolServersChipProps): React.JSX.Element {
  const clock = useClock();
  const { frame, readAgain } = useSessionMcpServers(props.bridge, props.sessionId, clock);
  // A read's `Try again` can end in the same words; the press count says them again.
  const [readAgainCount, setReadAgainCount] = useState(0);
  const [isOpen, setIsOpen] = useState(false);
  const [refusal, setRefusal] = useState<ExtendedRefusal | undefined>(undefined);
  const [failedSwitch, setFailedSwitch] = useState<FailedSwitch | undefined>(undefined);
  const { session, project } = useSessionProject(
    sessionDirectoryFeedFor(props.bridge),
    projectListFeedFor(props.bridge),
    props.sessionId,
  );
  const chip = readToolServersChip(frame?.kind === "listed" ? frame.servers : []);
  const isProjectSwitch = frame?.kind === "listed" && frame.switchScope === "project";
  // A chat keeps its own switch; a project session's is the project's.
  const offPlace = session?.shape === "chat" ? "this chat" : project?.name;
  // A failure stays until a newer list shows its row switched the way it was pressed.
  const shownFailure =
    failedSwitch !== undefined &&
    frame?.kind === "listed" &&
    frame.servers.some(
      (server) =>
        server.serverName === failedSwitch.serverName && server.enabled !== failedSwitch.enabled,
    )
      ? failedSwitch
      : undefined;
  const setEnabled = (serverName: string, enabled: boolean): void => {
    void updateSessionMcpServerEnabled(props.bridge, props.sessionId, serverName, enabled).then(
      (reply) => {
        const refused = reply.status === "refused" ? reply.refusal : undefined;
        setFailedSwitch(
          isProjectSwitch && refused !== undefined
            ? { serverName, enabled, cause: refused.cause }
            : undefined,
        );
        setRefusal(isProjectSwitch ? undefined : refused);
      },
    );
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
        frame?.kind === "listed"
          ? frame.servers.flatMap((server) =>
              [true, false].map((enabled) => ({
                name: (enabled ? "on " : "off ") + server.serverName,
                aliases: [(enabled ? "enable " : "disable ") + server.serverName],
                choose: () => setEnabled(server.serverName, enabled),
              })),
            )
          : [],
    },
  });
  const row = (server: SessionMcpServer, isWorking: boolean): React.JSX.Element => (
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
        <HoverLabel text={server.reason} textRole="description">
          <span className="meridian-composer-tool-server__state">
            {MCP_SERVER_STATUS_WORDS[server.status]}
          </span>
        </HoverLabel>
      )}
      <Switch
        checked={server.enabled}
        label={server.serverName}
        onCheckedChange={(enabled) => {
          setEnabled(server.serverName, enabled);
        }}
      />
      {server.pendingUntilNextTurn ? (
        <span className="meridian-composer-tool-server__pending">Applies at the next turn</span>
      ) : null}
      {isProjectSwitch && !server.enabled && offPlace !== undefined ? (
        <span className="meridian-composer-tool-server__scope">Off in {offPlace}</span>
      ) : null}
      {shownFailure?.serverName === server.serverName ? (
        <span className="meridian-composer-tool-server__failure">
          {shownFailure.enabled ? "Couldn't switch on" : "Couldn't switch off"}
          {shownFailure.cause === undefined ? null : ` · ${shownFailure.cause}`}
        </span>
      ) : null}
    </li>
  );
  return (
    <Popover.Root
      open={isOpen}
      onOpenChange={(open) => {
        setIsOpen(open);
        if (!open) {
          setFailedSwitch(undefined);
        }
      }}
    >
      <ComposerChip name="Tool servers" value={chip.label}>
        {(content) => (
          <Popover.Trigger className="meridian-composer-chip">{content}</Popover.Trigger>
        )}
      </ComposerChip>
      <OverlayPopoverPopup className="meridian-composer-tool-servers" side="top" sideOffset={4}>
        {frame === undefined ? (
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
        {refusal === undefined ? null : <InlineRefusal {...refusal} />}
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

// A project switch that did not land: the row pressed, the way it was pressed, and the provider's
// own words on why, where it gave any.
interface FailedSwitch {
  readonly serverName: string;
  readonly enabled: boolean;
  readonly cause: string | undefined;
}
