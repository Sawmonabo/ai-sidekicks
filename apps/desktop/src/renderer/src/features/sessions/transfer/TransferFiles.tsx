import { useMemo, useState } from "react";
import type {
  WorkspaceTransferFile,
  WorkspaceTransferPreview,
} from "@ai-sidekicks/contracts/repo/transfer";
import { formatCount, quantity } from "#renderer/lib/wire/figures.js";

type Path = WorkspaceTransferFile["path"];
const PAGE_SIZE = 50;

/** Tracked edits travel together. Only explicit additions leave this list in the request. */
export function TransferFiles({
  workspace,
  selected,
  onChange,
}: {
  readonly workspace: WorkspaceTransferPreview;
  readonly selected: ReadonlySet<Path>;
  readonly onChange: (next: ReadonlySet<Path>) => void;
}): React.JSX.Element {
  const { files } = workspace;
  const { summary, added } = useMemo(() => changeSummary(workspace), [workspace]);
  const [start, setStart] = useState(0);
  const end = Math.min(start + PAGE_SIZE, files.length);
  const [open, setOpen] = useState(!workspace.git);
  if (!files.length) return <span className="meridian-dialog__description">{summary}</span>;
  return (
    <details open={open} onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary>
        {summary}
        {added > 0 &&
          " · " + formatCount(selected.size) + (workspace.git ? " new selected" : " selected")}
      </summary>
      {open && (
        <>
          {files.length > PAGE_SIZE && (
            <div className="meridian-session-transfer__line">
              <button
                type="button"
                className="meridian-clickable-word"
                disabled={start === 0}
                onClick={() => setStart(start - PAGE_SIZE)}
              >
                Previous
              </button>
              <span>
                {formatCount(start + 1)}–{formatCount(end)} of {formatCount(files.length)}
              </span>
              <button
                type="button"
                className="meridian-clickable-word"
                disabled={end === files.length}
                onClick={() => setStart(end)}
              >
                Next
              </button>
            </div>
          )}
          <div className="meridian-session-transfer__files" key={start}>
            {files.slice(start, end).map((file) => {
              const { path, ignored, untracked, staged, unstaged, deleted } = file;
              const name = <bdi className="meridian-session-transfer__path">{path}</bdi>;
              // An index deletion and the new file at the same path travel independently.
              const states = [
                staged && "Staged",
                unstaged && "Unstaged",
                deleted && "Deleted",
                ignored && (deleted ? "Ignored replacement excluded" : "Ignored, excluded"),
              ].filter(Boolean);
              const tracked = states.length > 0 && (
                <span>
                  {name} · {states.join(" · ")}
                </span>
              );
              if (ignored || !untracked) return <div key={path}>{tracked}</div>;
              return (
                <div key={path} className="meridian-session-transfer__line">
                  {tracked}
                  <label>
                    <input
                      type="checkbox"
                      aria-label={tracked ? "Include replacement for " + path : undefined}
                      checked={selected.has(path)}
                      onChange={(event) => {
                        const next = new Set(selected);
                        if (event.currentTarget.checked) next.add(path);
                        else next.delete(path);
                        onChange(next);
                      }}
                    />{" "}
                    {tracked ? "Include replacement" : name}
                  </label>
                </div>
              );
            })}
          </div>
        </>
      )}
    </details>
  );
}

function changeSummary({ git, files, localCommits }: WorkspaceTransferPreview) {
  let staged = 0,
    unstaged = 0,
    added = 0,
    ignored = 0,
    deleted = 0;
  for (const file of files) {
    if (file.staged) staged++;
    if (file.unstaged) unstaged++;
    if (file.deleted) deleted++;
    if (file.ignored) ignored++;
    else if (file.untracked) added++;
  }
  const summary = [
    ...(git
      ? [
          quantity(localCommits, "local commit"),
          formatCount(staged) + " staged",
          formatCount(unstaged) + " unstaged",
          formatCount(added) + " new",
        ]
      : [quantity(added, "file")]),
    deleted && formatCount(deleted) + " deleted",
    ignored && formatCount(ignored) + " ignored",
  ]
    .filter(Boolean)
    .join(" · ");
  return { summary, added };
}
