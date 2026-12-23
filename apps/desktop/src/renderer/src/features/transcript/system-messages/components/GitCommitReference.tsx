import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import type { SystemMessageContent } from "../content.js";

/** Display Git's abbreviation and copy the full object name. */
export function GitCommitReference({
  commit,
}: {
  readonly commit: NonNullable<SystemMessageContent["commit"]>;
}): React.JSX.Element {
  const { copy, status } = useClipboardCopy({ text: commit.commitId });
  return (
    <>
      {" · "}
      <button
        type="button"
        className="meridian-clickable-word"
        aria-label={`Copy commit ID ${commit.shortId}`}
        onClick={copy}
      >
        {status === "copied" ? "Copied" : status === "failed" ? "Couldn't copy" : commit.shortId}
      </button>
      {` · ${commit.subject}`}
    </>
  );
}
