import { useRef } from "react";
import type { DiffCommit } from "@ai-sidekicks/contracts/git/local";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { formatDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";

/** Selecting the subject narrows the comparison. The short id only copies the full id. */
export function CommitPicker({
  commits,
  selected,
  change,
}: {
  readonly commits: readonly DiffCommit[];
  readonly selected: DiffCommit["commitId"] | undefined;
  readonly change: (commit?: DiffCommit) => void;
}): React.JSX.Element {
  const menu = useRef<HTMLDetailsElement>(null);
  function pick(commit?: DiffCommit): void {
    if (menu.current) menu.current.open = false;
    change(commit);
  }
  return (
    <details ref={menu}>
      <summary>
        {commits.find((commit) => commit.commitId === selected)?.subject ?? "All commits"}
      </summary>
      <button type="button" className="meridian-clickable-word" onClick={() => pick()}>
        All commits
      </button>
      {commits.map((commit) => (
        <CommitRow key={commit.commitId} commit={commit} pick={pick} />
      ))}
    </details>
  );
}

function CommitRow({
  commit,
  pick,
}: {
  readonly commit: DiffCommit;
  readonly pick: (commit: DiffCommit) => void;
}): React.JSX.Element {
  const copy = useClipboardCopy({ text: commit.commitId });
  const locale = useClockLocale();
  return (
    <div className="meridian-review__line">
      <CopyButton clipboardCopy={copy} label={commit.shortId} />
      <button type="button" className="meridian-clickable-word" onClick={() => pick(commit)}>
        {commit.subject}
      </button>
      {commit.agent?.name}
      {formatDateTime(commit.landedAt, locale)}
    </div>
  );
}
