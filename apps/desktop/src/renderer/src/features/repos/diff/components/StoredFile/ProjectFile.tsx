import "./StoredFile.css";

import { useMemo, useState } from "react";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { NO_PREVIEW_LINE } from "#renderer/lib/no-preview.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { CheckoutComparison } from "#renderer/store/review-comparison.js";
import type { DiffModel } from "../../model.js";
import type { ReviewSession } from "../../review.js";
import { FileActions } from "../FileActions.js";
import { FilePathLabel } from "../FilePathLabel.js";
import { FileLines } from "./FileLines.js";
import { FileWindowFailure } from "./FileWindowFailure.js";
import { readWorkingFile, type WorkingFile } from "./working-reader.js";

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
  const checkout =
    comparison.checkout ?? (source.scope === "changes" ? source.checkout : undefined);
  const [attempt, setAttempt] = useState(0);
  const revision = useMemo(() => ({ comparison, attempt }), [comparison, attempt]);
  const { value } = useSubjectRead<DaemonReply<WorkingFile>, Reading>(
    bridge,
    JSON.stringify([sessionId, path, line, checkout?.workspaceId, checkout?.version]),
    (_key, signal) =>
      readWorkingFile(bridge, { sessionId, path, ...(checkout && { checkout }) }, signal),
    {
      unsettled: () => ({ attempt }),
      settled: (reply): Reading => {
        if (reply.status === "refused") return { ...value, failure: reply.refusal };
        const prior = value.file;
        const next = reply.value;
        if (
          value.attempt === attempt &&
          prior?.revision === next.revision &&
          prior.fileRef === next.fileRef &&
          prior.pages &&
          next.pages?.matchesRanges(prior.pages)
        ) {
          return { file: { ...next, pages: prior.pages }, attempt };
        }
        return { file: next, attempt };
      },
    },
    revision,
  );
  const retry = (): void => setAttempt((number) => number + 1);
  const { file, failure } = value;
  return (
    <div className="meridian-stored-file">
      <div className="meridian-review__line meridian-stored-file__path">
        <FilePathLabel path={path} />
        {showChanges && (
          <button type="button" className="meridian-clickable-word" onClick={showChanges}>
            Show changes
          </button>
        )}
        <FileActions path={path} fileRef={file?.fileRef} line={line} reload={retry} />
      </div>
      {file?.pages ? (
        <FileLines
          current={file.pages}
          refreshed={file}
          name={path}
          line={line}
          reload={retry}
          reloadFailure={failure}
        />
      ) : failure ? (
        <FileWindowFailure failure={failure} retry={retry} />
      ) : file === undefined ? (
        <LoadingNotice clock={clock} placement="block" title="Loading…" />
      ) : (
        <p>{NO_PREVIEW_LINE}</p>
      )}
    </div>
  );
}

interface Reading {
  readonly attempt: number;
  readonly file?: WorkingFile;
  readonly failure?: Refusal;
}
