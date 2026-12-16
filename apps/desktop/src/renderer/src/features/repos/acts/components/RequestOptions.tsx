import { useId, useRef, useState } from "react";
import type { ChangeRequestFormValues } from "@ai-sidekicks/contracts/git/local";
import type { RepoMountId } from "@ai-sidekicks/contracts/repo/mount";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { callDaemon, type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** Each list can be retried without disturbing the text or any existing selection. */
export function RequestOptions({
  bridge,
  sessionId,
  repoMountId,
  options,
  change,
}: {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly repoMountId: RepoMountId;
  readonly options: Options;
  readonly change: (options: Options) => void;
}): React.JSX.Element {
  const branches = useChoices(
    bridge,
    repoMountId,
    "branch list",
    (signal) => callDaemon(bridge, "project.branch.list", { repoMountId }, { signal }),
    (value) => value.branches.map((branch) => branch.name),
  );
  const reviewers = useChoices(
    bridge,
    sessionId,
    "reviewers",
    (signal) => callDaemon(bridge, "git.reviewer.list", { sessionId }, { signal }),
    (value) => value.reviewers.map((item) => item.login),
  );
  const labels = useChoices(
    bridge,
    sessionId,
    "labels",
    (signal) => callDaemon(bridge, "git.label.list", { sessionId }, { signal }),
    (value) => value.labels.map((item) => item.name),
  );
  return (
    <>
      <div className="meridian-ship__line">
        <BasePicker
          base={options.base}
          choices={branches.choices}
          change={(base) => change({ ...options, base })}
        />
        <label>
          <input
            type="checkbox"
            checked={options.draft}
            onChange={(event) => change({ ...options, draft: event.currentTarget.checked })}
          />{" "}
          Open as draft
        </label>
      </div>
      {branches.failure}
      <Selections
        label="Reviewers"
        choices={reviewers.choices}
        selected={options.reviewers}
        change={(reviewers) => change({ ...options, reviewers })}
      />
      {reviewers.failure}
      <Selections
        label="Labels"
        choices={labels.choices}
        selected={options.labels}
        change={(labels) => change({ ...options, labels })}
      />
      {labels.failure}
    </>
  );
}

type Options = Omit<ChangeRequestFormValues, "title" | "description">;

function useChoices<T>(
  bridge: PlatformBridge,
  id: string,
  name: string,
  read: (signal: AbortSignal) => Promise<DaemonReply<T>>,
  names: (value: T) => string[],
) {
  const [revision, refresh] = useState(0);
  const { value } = useSubjectRead<DaemonReply<T>, DaemonReply<T> | undefined>(
    bridge,
    id,
    (_key, signal) => read(signal),
    { unsettled: () => undefined, settled: (reply) => reply },
    revision,
  );
  return {
    choices: value?.status === "served" ? names(value.value) : undefined,
    failure:
      value?.status === "refused" ? (
        <div className="meridian-ship__line">
          Couldn't load {name}
          <TryAgainButton onPress={() => refresh((current) => current + 1)} />
        </div>
      ) : null,
  };
}

function Selections({
  label,
  choices,
  selected,
  change,
}: {
  readonly label: string;
  readonly choices: readonly string[] | undefined;
  readonly selected: readonly string[];
  readonly change: (next: string[]) => void;
}): React.JSX.Element {
  const list = useId();
  const [typed, setTyped] = useState("");
  function add(value: string): void {
    const item = value.trim();
    if (item !== "" && !selected.includes(item)) change([...selected, item]);
    setTyped("");
  }
  return (
    <div className="meridian-ship__line">
      <label className="meridian-form__field">
        {label}
        <input
          className="meridian-form__input"
          list={list}
          value={typed}
          onChange={(event) => setTyped(event.currentTarget.value)}
          onBlur={() => add(typed)}
          onKeyDown={(event) => {
            if (event.nativeEvent.isComposing) return;
            if (event.key === "Enter") {
              event.preventDefault();
              add(typed);
            } else if (event.key === "Backspace" && typed === "") change(selected.slice(0, -1));
          }}
        />
      </label>
      <datalist id={list}>
        {choices
          ?.filter((item) => !selected.includes(item))
          .map((item) => (
            <option key={item} value={item} />
          ))}
      </datalist>
      {selected.map((item) => (
        <button
          type="button"
          className="meridian-clickable-word"
          aria-label={`Remove ${item}`}
          key={item}
          onClick={() => change(selected.filter((value) => value !== item))}
        >
          {item} ×
        </button>
      ))}
    </div>
  );
}

const BRANCH_ROWS = 8;

function BasePicker({
  base,
  choices,
  change,
}: {
  readonly base: string;
  readonly choices: readonly string[] | undefined;
  readonly change: (base: string) => void;
}): React.JSX.Element {
  const [filter, setFilter] = useState<string>();
  const [index, setIndex] = useState(0);
  const trigger = useRef<HTMLButtonElement>(null);
  const filtered =
    filter === undefined
      ? []
      : (choices?.filter((choice) => choice.toLowerCase().includes(filter.toLowerCase())) ?? []);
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
                  if (filtered[index] !== undefined) close(filtered[index]);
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
                key={item}
                id={`${list}-${first + offset}`}
                className="meridian-clickable-word"
                role="option"
                tabIndex={-1}
                aria-selected={first + offset === index}
                onMouseDown={(event) => event.preventDefault()}
                onClick={() => close(item)}
              >
                {item}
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
