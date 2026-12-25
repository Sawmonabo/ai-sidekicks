import "./StoredFile.css";

import { useCallback } from "react";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { NO_PREVIEW_LINE } from "#renderer/lib/no-preview.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { unreadableFileReason, type DiffModel } from "../../model.js";
import type { CheckoutComparison, ReviewSession } from "../../review.js";
import { FileActions } from "../FileActions.js";
import { FileLines } from "./FileLines.js";

/** Show the working file when the requested path or line has no patch to reveal. */
export function ProjectFile({
  session,
  source,
  path,
  line,
  comparison,
  showChanges,
}: {
  readonly session: ReviewSession;
  readonly source: CheckoutComparison;
  readonly path: string;
  readonly line: number | undefined;
  readonly comparison: DiffModel;
  readonly showChanges?: () => void;
}): React.JSX.Element {
  const clock = useClock();
  const { bridge, sessionId } = session;
  const checkout = source.scope === "changes" ? source.checkout : undefined;
  const read = useCallback(
    (signal: AbortSignal) =>
      callDaemon(
        bridge,
        "project.file.read",
        { sessionId, path, ...(checkout && { checkout }) },
        { signal },
      ),
    [bridge, sessionId, path, checkout, comparison],
  );
  const { reply, retry } = useDaemonRead(read);
  const result = reply?.status === "served" ? reply.value : undefined;
  const absolute = result && "openFile" in result ? result.openFile?.path : undefined;
  const fileRef = absolute && reply?.status === "served" ? reply.fileRefs?.[absolute] : undefined;
  return (
    <div className="meridian-stored-file">
      <div className="meridian-review__line meridian-stored-file__path">
        <WireFigure value={path} truncate />
        {showChanges && (
          <button type="button" className="meridian-clickable-word" onClick={showChanges}>
            Show changes
          </button>
        )}
        <FileActions path={path} fileRef={fileRef} line={line} reload={retry} />
      </div>
      {reply?.status === "refused" ? (
        <Nothing
          kind="error"
          placement="block"
          title="Couldn't load file"
          action={<TryAgainButton onPress={retry} />}
          attempt={reply.refusal}
        />
      ) : !result ? (
        <LoadingNotice clock={clock} placement="block" title="Loading…" />
      ) : result.outcome === "lines" ? (
        <FileLines current={result.lines} name={path} line={line} />
      ) : (
        <p>
          {result.outcome === "unreadable" ? unreadableFileReason(result.reason) : NO_PREVIEW_LINE}
        </p>
      )}
    </div>
  );
}
