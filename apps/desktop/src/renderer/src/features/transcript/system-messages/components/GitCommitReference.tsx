import { COPY_OUTCOME_WORDS } from "#renderer/components/CopyButton/CopyButton.js";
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
        data-copy-as-text=""
        aria-label={`Copy commit ID ${commit.shortId}`}
        onClick={copy}
      >
        {status === "rest" ? commit.shortId : COPY_OUTCOME_WORDS[status]}
      </button>
      {` · ${commit.subject}`}
    </>
  );
}
