import { useState, type ReactNode } from "react";

import type { RepoMountListEntry } from "@ai-sidekicks/contracts/repo/folders";
import type { WorktreeStatusRecord } from "@ai-sidekicks/contracts/worktree/lifecycle";
import { WorktreeRemovalConfirm } from "#renderer/components/FolderRemovalConfirm/WorktreeRemovalConfirm.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { placedPath } from "#renderer/lib/place.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { busyFolderWords } from "#renderer/lib/worktree-removal.js";
import { retireWorktree } from "#renderer/services/daemon/worktree/retire.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { listedSessionName } from "#renderer/store/session/directory/display-title.js";
import type { SessionDirectoryState } from "#renderer/store/session/directory/state.js";

/** The path and usage are from the mount inventory even when the Git probe failed. */
export function MountedFolderRow(props: {
  readonly mount: RepoMountListEntry;
  readonly children?: ReactNode;
}): ReactNode {
  const { origin, path, place, usingSessionCount } = props.mount;
  return (
    <div className="meridian-mount-list__row">
      <div className="meridian-mount-list__path">
        <WireFigure value={placedPath(path, place)} />
        {origin.kind === "worktree" ? " · worktree" : null}
        <div className="meridian-settings-page__aside">
          {usingSessionCount === 0
            ? "Nothing is using it."
            : usingSessionCount === 1
              ? "1 session is using this folder."
              : `${formatCount(usingSessionCount)} sessions are using this folder.`}
        </div>
      </div>
      {props.children}
    </div>
  );
}

/** Re-read a stale plain removal before asking for discard consent with the new figures. */
export function WorktreeRemoval(props: {
  readonly bridge: PlatformBridge;
  readonly tree: Extract<WorktreeStatusRecord, { madeBy: "app" }>;
  readonly sessionDirectory: SessionDirectoryState;
  readonly refresh: () => void;
}): ReactNode {
  const { bridge, sessionDirectory, tree, refresh } = props;
  const { runningSessionId, worktreeId } = tree;
  const [confirming, setConfirming] = useState(false);
  const [pending, setPending] = useState(false);
  const [stale, setStale] = useState<typeof tree>();
  const [failure, setFailure] = useState<string>();
  const busy = (id: string | undefined): string =>
    busyFolderWords(id === undefined ? undefined : listedSessionName(sessionDirectory, id));
  const remove = (discard: boolean): void => {
    setPending(true);
    setFailure(undefined);
    void retireWorktree(bridge, worktreeId, tree.name, discard, (id) =>
      listedSessionName(sessionDirectory, id),
    ).then((reply) => {
      setPending(false);
      if (reply.outcome === "removed") {
        setConfirming(false);
        refresh();
      } else if (reply.outcome === "changed") {
        setStale(tree);
        refresh();
      } else {
        setFailure(reply.detail);
        if (reply.outcome === "busy") {
          setConfirming(false);
          refresh();
        }
      }
    });
  };
  return (
    <>
      {confirming && runningSessionId === null ? (
        <WorktreeRemovalConfirm
          risks={tree.risks}
          pending={pending || stale === tree}
          onCancel={() => {
            setConfirming(false);
            setFailure(undefined);
          }}
          onConfirm={remove}
        />
      ) : (
        <HoverLabel
          text={runningSessionId === null ? undefined : busy(runningSessionId)}
          textRole="description"
        >
          <button
            type="button"
            className="meridian-clickable-word"
            aria-disabled={runningSessionId !== null}
            disabled={pending}
            onClick={() => {
              if (runningSessionId === null) {
                setConfirming(true);
                setFailure(undefined);
              }
            }}
          >
            Remove
          </button>
        </HoverLabel>
      )}
      {failure === undefined ? null : (
        <InlineRefusal code="worktree-remove-refused" detail={failure} />
      )}
    </>
  );
}
