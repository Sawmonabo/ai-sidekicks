import { useId, useRef, useState } from "react";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { ProjectBranchListResponse } from "@ai-sidekicks/contracts/repo/git-reads";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

const BRANCH_ROWS = 8;

/** Filter the daemon's ordered list without excluding branches checked out elsewhere. */
export function BasePicker({
  base,
  bridge,
  repoMountId,
  change,
}: {
  readonly base: string;
  readonly bridge: PlatformBridge;
  readonly repoMountId: RepoMountId;
  readonly change: (base: string) => void;
}): React.JSX.Element {
  const [revision, refresh] = useState(0);
  type Reply = DaemonReply<ProjectBranchListResponse>;
  const { value } = useSubjectRead<Reply, Reply | undefined>(
    bridge,
    repoMountId,
    (_key, signal) => callDaemon(bridge, "project.branch.list", { repoMountId }, { signal }),
    { unsettled: () => undefined, settled: (reply) => reply },
    revision,
  );
  const listing = value?.status === "served" ? value.value : undefined;
  const choices = listing?.branches;
  const [filter, setFilter] = useState<string>();
  const [index, setIndex] = useState(0);
  const trigger = useRef<HTMLButtonElement>(null);
  const filtered =
    filter === undefined
      ? []
      : (choices?.filter((choice) => choice.name.toLowerCase().includes(filter.toLowerCase())) ??
        []);
  const first = Math.max(0, index - BRANCH_ROWS + 1);
  const visible = filtered.slice(first, first + BRANCH_ROWS);
  const list = useId();
  function close(branch?: string): void {
    if (branch !== undefined) change(branch);
    setFilter(undefined);
    trigger.current?.focus();
  }
  return (
    <div
      onBlur={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget)) setFilter(undefined);
      }}
    >
      <button
        type="button"
        ref={trigger}
        className="meridian-clickable-word"
        disabled={choices === undefined}
        aria-expanded={filter !== undefined}
        onClick={() => {
          setFilter(filter === undefined ? "" : undefined);
          setIndex(0);
        }}
      >
        Base · {base}
      </button>
      {value?.status === "refused" && (
        <>
          Couldn't load branch list <TryAgainButton onPress={() => refresh((n) => n + 1)} />
        </>
      )}
      {filter !== undefined && (
        <div>
          <input
            ref={(element) => {
              if (element !== null && filter === "") element.focus();
            }}
            role="combobox"
            aria-label="Filter branches"
            aria-controls={list}
            aria-expanded="true"
            aria-activedescendant={filtered[index] === undefined ? undefined : `${list}-${index}`}
            value={filter}
            className="meridian-form__input"
            onChange={(event) => {
              setFilter(event.currentTarget.value);
              setIndex(0);
            }}
            onKeyDown={(event) => {
              if (event.nativeEvent.isComposing) return;
              switch (event.key) {
                case "ArrowDown":
                  setIndex(Math.max(0, Math.min(filtered.length - 1, index + 1)));
                  break;
                case "ArrowUp":
                  setIndex(Math.max(0, index - 1));
                  break;
                case "Enter":
                  if (filtered[index] !== undefined) close(filtered[index].name);
                  break;
                case "Escape":
                  close();
                  break;
                default:
                  return;
              }
              event.preventDefault();
              event.stopPropagation();
            }}
          />
          <div id={list} role="listbox" aria-label="Base branch">
            {visible.map((item, offset) => (
              <button
                type="button"
                key={item.name}
                id={`${list}-${first + offset}`}
                className="meridian-clickable-word"
                role="option"
                tabIndex={-1}
                aria-selected={first + offset === index}
                onMouseDown={(event) => event.preventDefault()}
                onClick={() => close(item.name)}
              >
                {item.name}
                {item.ahead ? ` ↑${formatCount(item.ahead)}` : ""}
                {item.behind ? ` ↓${formatCount(item.behind)}` : ""}
                {item.heldBy
                  ? ` · ${item.heldBy.name}`
                  : item.name === listing?.defaultBranch
                    ? " · default"
                    : ""}
              </button>
            ))}
          </div>
          {filtered.length === 0 && <span>No matching branches</span>}
          {filtered.length > visible.length && (
            <span>
              Showing {formatCount(visible.length)} of {formatCount(filtered.length)} branches
            </span>
          )}
        </div>
      )}
    </div>
  );
}
