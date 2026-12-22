import { useState, type ReactNode } from "react";

import type { RemovedWorktree } from "@ai-sidekicks/contracts/worktree/removed";
import { FolderRemovalConfirm } from "#renderer/components/FolderRemovalConfirm/FolderRemovalConfirm.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useProjectEdit } from "#renderer/features/settings/hooks/useProjectEdit.js";
import { formatByteQuantity, formatDate, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { usePutBackWorktree } from "#renderer/services/daemon/hooks/usePutBackWorktree.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";

/** Deleting a kept copy is permanent, including the last way to recover an unreadable tree. */
export function KeptWorktreeRow(props: {
  readonly bridge: PlatformBridge;
  readonly tree: RemovedWorktree;
  readonly canRetrySize: boolean;
  readonly refresh: (message?: string) => void;
}): ReactNode {
  const { bridge, refresh, tree } = props;
  const { removedWorktreeId, name, removedAt, sizeBytes, unreadablePutBackFolder } = tree;
  const locale = useClockLocale();
  const size = sizeBytes === null ? undefined : formatByteQuantity(sizeBytes, locale);
  const [confirming, setConfirming] = useState(false);
  const deletion = useProjectEdit();
  const putBack = usePutBackWorktree(bridge);
  const pending = deletion.pending || putBack.pending;
  return (
    <div className="meridian-mount-list__row">
      <div className="meridian-mount-list__path">
        <WireFigure value={name} /> · removed{" "}
        <WireFigure
          value={formatDate(removedAt, locale, "monthDay")}
          hoverLabel={formatZonedDateTime(removedAt, locale)}
        />{" "}
        ·{" "}
        {size !== undefined ? (
          <WireFigure value={size.text} hoverLabel={size.exactText} />
        ) : props.canRetrySize ? (
          <InlineRefusal
            isQuiet
            code="worktree-size-unavailable"
            detail="Couldn't read size"
            onTryAgain={() => refresh()}
          />
        ) : (
          "Measuring…"
        )}
      </div>
      {confirming ? (
        <FolderRemovalConfirm
          label="Delete now"
          pending={pending}
          onCancel={() => {
            setConfirming(false);
            deletion.clear();
          }}
          onConfirm={() =>
            deletion.submit(
              () => callDaemon(bridge, "worktree.removed.delete", { removedWorktreeId }),
              () => refresh(),
            )
          }
        >
          Delete the kept copy of <WireFigure value={name} />?{" "}
          {unreadablePutBackFolder === null ? null : (
            <>
              <WireFigure value={unreadablePutBackFolder} /> was put back from it and git can't read
              that folder now, so this copy is the only way to rebuild it.{" "}
            </>
          )}
          This cannot be undone.
        </FolderRemovalConfirm>
      ) : (
        <>
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={pending}
            onClick={() => putBack.restore(tree, refresh)}
          >
            Put back
          </button>
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={pending}
            onClick={() => setConfirming(true)}
          >
            Delete now
          </button>
          {putBack.failure === undefined ? null : (
            <InlineRefusal code="worktree-restore-refused" detail={putBack.failure} />
          )}
        </>
      )}
      {deletion.refusal === undefined ? null : (
        <InlineRefusal
          code={deletion.refusal.code}
          detail={deletion.refusal.detail}
          attempt={deletion.refusal}
        />
      )}
    </div>
  );
}
