import { useState, type ReactNode } from "react";

import type { ProjectListEntry } from "@ai-sidekicks/contracts/project";
import { FolderRemovalConfirm } from "#renderer/components/FolderRemovalConfirm/FolderRemovalConfirm.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { busyFolderWords } from "#renderer/lib/worktree-removal.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { listedSessionName } from "#renderer/store/session/directory/display-title.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { settingsControlAnchor } from "../control/anchor.js";
import type { SettingsControl } from "../types.js";

/** Projects and Runtime both detach a folder, leaving the checkout and session history intact. */
export function ProjectRemoval(props: {
  readonly bridge: PlatformBridge;
  readonly project: ProjectListEntry;
  readonly sessionDirectory: SessionDirectoryState;
  readonly label: "Delete" | "Remove";
  readonly control?: SettingsControl;
  readonly onRemoved?: () => void;
}): ReactNode {
  const { bridge, project, sessionDirectory, label } = props;
  const { repoMountId, runningSessionId } = project;
  const [confirming, setConfirming] = useState(false);
  const { pending, submit, refusal, clear } = useRowEdit();
  if (repoMountId === null) return null;
  const isBusy = runningSessionId !== null;
  const busy = (id: string | undefined): string =>
    busyFolderWords(id === undefined ? undefined : listedSessionName(sessionDirectory, id));
  return (
    <>
      {confirming && !isBusy ? (
        <FolderRemovalConfirm
          label="Delete"
          pending={pending}
          onCancel={() => {
            setConfirming(false);
            clear();
          }}
          onConfirm={() => {
            submit(() => callDaemon(bridge, "repoMount.detach", { repoMountId }), props.onRemoved);
          }}
        >
          Delete <WireFigure value={project.name} />? Its sessions stay.
          <br />
          The folder on disk stays.
          <br />
          This cannot be undone.
        </FolderRemovalConfirm>
      ) : (
        <HoverLabel text={isBusy ? busy(runningSessionId) : undefined} textRole="description">
          <button
            {...(props.control ? settingsControlAnchor(props.control) : {})}
            type="button"
            className="meridian-clickable-word"
            aria-disabled={isBusy}
            disabled={pending}
            onClick={() => {
              if (!isBusy) setConfirming(true);
            }}
          >
            {label}
          </button>
        </HoverLabel>
      )}
      {refusal === undefined ? null : (
        <InlineRefusal
          isQuiet
          code={refusal.code}
          detail={
            refusal.code === "repoMount.detachConflict"
              ? busy(refusal.holder?.sessionId)
              : refusal.detail
          }
          attempt={refusal}
        />
      )}
    </>
  );
}
