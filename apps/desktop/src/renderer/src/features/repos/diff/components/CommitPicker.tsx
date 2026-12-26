import { useRef } from "react";
import type { GitDiffRange } from "@ai-sidekicks/contracts/repo/git-reads";
import type { DiffCommit } from "@ai-sidekicks/contracts/git/local";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { formatDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";

/** Selecting the subject narrows the comparison. The short id only copies the full id. */
export function CommitPicker({
  commits,
  selected,
  range,
  change,
}: {
  readonly commits: readonly DiffCommit[];
  readonly range: GitDiffRange | undefined;
  readonly selected: DiffCommit["commitId"] | undefined;
  readonly change: (commit?: DiffCommit) => void;
}): React.JSX.Element {
  const menu = useRef<HTMLDetailsElement>(null);
  const picked = commits.find((commit) => commit.commitId === selected);
  function pick(commit?: DiffCommit): void {
    if (menu.current) menu.current.open = false;
    change(commit);
  }
  return (
    <details ref={menu}>
      <summary>
        {range
          ? `${range.baseCommitId.slice(0, 8)}…${range.headCommitId.slice(0, 8)}`
          : picked
            ? `${picked.shortId} ${picked.subject}`
            : "All commits"}
      </summary>
      <button
        type="button"
        className="meridian-clickable-word"
        aria-pressed={!picked && !range}
        onClick={() => pick()}
      >
        All commits
      </button>
      {commits.map((commit) => (
        <CommitRow key={commit.commitId} commit={commit} selected={commit === picked} pick={pick} />
      ))}
    </details>
  );
}

function CommitRow({
  commit,
  selected,
  pick,
}: {
  readonly commit: DiffCommit;
  readonly selected: boolean;
  readonly pick: (commit: DiffCommit) => void;
}): React.JSX.Element {
  const copy = useClipboardCopy({ text: commit.commitId });
  const locale = useClockLocale();
  return (
    <div className="meridian-review__line">
      <CopyButton clipboardCopy={copy} label={commit.shortId} />
      <button
        type="button"
        className="meridian-clickable-word"
        aria-pressed={selected}
        onClick={() => pick(commit)}
      >
        {commit.subject} {commit.agent?.name} {formatDateTime(commit.landedAt, locale)}
      </button>
    </div>
  );
}
