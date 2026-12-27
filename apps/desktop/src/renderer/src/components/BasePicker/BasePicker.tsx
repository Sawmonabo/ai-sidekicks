import { useId, useRef, useState } from "react";
import type {
  ProjectBranchListEntry,
  ProjectBranchListResponse,
} from "@ai-sidekicks/contracts/repo/git-reads";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { formatCount, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { useBrowserBack } from "#renderer/hooks/useBrowserBack.js";
import { isPlainEscape, isVisibleKeyTarget } from "#renderer/lib/editable-target.js";
import "./BasePicker.css";

const BRANCH_ROWS = 8;

/** Review can compare with any other branch. New trees offer the current and free branches. */
export function BasePicker({
  base,
  listing,
  retry,
  source,
  head,
  initial = base,
  onOpenChange,
  change,
}: {
  readonly base: string;
  readonly listing: ProjectBranchListResponse | undefined;
  readonly retry: (() => void) | undefined;
  readonly source?: string;
  readonly head?: string;
  readonly initial?: string;
  readonly onOpenChange?: (open: boolean) => void;
  readonly change: (base: string) => void;
}): React.JSX.Element {
  const [reason, setReason] = useState<string>();
  const choices = listing?.branches;
  const [filter, setQuery] = useState<string>();
  function setFilter(query: string | undefined): void {
    if ((query === undefined) !== (filter === undefined)) onOpenChange?.(query !== undefined);
    setQuery(query);
  }
  const [cursor, setIndex] = useState<number>();
  const trigger = useRef<HTMLButtonElement>(null);
  const filtered =
    filter === undefined
      ? []
      : (choices?.filter(
          (choice) =>
            choice.name !== head && choice.name.toLowerCase().includes(filter.toLowerCase()),
        ) ?? []);
  // Opening can precede the list read. Follow the selected base until the user navigates.
  const index = Math.max(
    0,
    Math.min(
      filtered.length - 1,
      cursor ?? filtered.findIndex((choice) => choice.name === initial),
    ),
  );
  const first = Math.floor(index / BRANCH_ROWS) * BRANCH_ROWS;
  const visible = filtered.slice(first, first + BRANCH_ROWS);
  const locale = useClockLocale();
  const lastUpdated =
    visible.length > 0 && listing?.countsAsOf !== undefined
      ? ` · Last updated ${formatZonedDateTime(listing.countsAsOf, locale)}`
      : "";
  const list = useId();
  function heldByOther(branch: ProjectBranchListEntry): string | undefined {
    return source !== undefined && branch.name !== source && branch.heldBy
      ? `Checked out in ${branch.heldBy.name}. Pick that tree from the switcher.`
      : undefined;
  }
  function close(branch?: ProjectBranchListEntry): void {
    const refusal = branch && heldByOther(branch);
    setReason(refusal);
    if (refusal !== undefined) return;
    if (branch !== undefined) change(branch.name);
    setFilter(undefined);
    trigger.current?.focus();
  }
  useBrowserBack(
    "list",
    filter === undefined
      ? undefined
      : () => (isVisibleKeyTarget(trigger.current) ? close : undefined),
  );
  return (
    <div
      onKeyDown={(event) => {
        if (filter === undefined || !isPlainEscape(event.nativeEvent)) return;
        event.preventDefault();
        event.stopPropagation();
        if (!event.repeat) close();
      }}
      onBlur={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget)) setFilter(undefined);
      }}
    >
      <button
        type="button"
        ref={trigger}
        className="meridian-clickable-word"
        aria-expanded={filter !== undefined}
        onClick={() => {
          setFilter(filter === undefined ? "" : undefined);
          setReason(undefined);
          setIndex(undefined);
        }}
      >
        Base · {base}
      </button>
      {retry && (
        <>
          Couldn't load branch list <TryAgainButton onPress={retry} />
        </>
      )}
      {filter !== undefined && (
        <div className="meridian-base-picker">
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
              setReason(undefined);
              setFilter(event.currentTarget.value);
              setIndex(event.currentTarget.value ? 0 : undefined);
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
                case "PageDown":
                  setIndex(Math.max(0, Math.min(filtered.length - 1, index + BRANCH_ROWS)));
                  break;
                case "PageUp":
                  setIndex(Math.max(0, index - BRANCH_ROWS));
                  break;
                case "Enter":
                  if (filtered[index] !== undefined) close(filtered[index]);
                  break;
                default:
                  return;
              }
              event.preventDefault();
              event.stopPropagation();
            }}
          />
          <div
            id={list}
            role="listbox"
            aria-label="Base branch"
            className="meridian-base-picker__list"
          >
            {visible.map((item, offset) => (
              <HoverLabel key={item.name} text={heldByOther(item)} textRole="description">
                <button
                  type="button"
                  id={`${list}-${first + offset}`}
                  className="meridian-clickable-word"
                  role="option"
                  tabIndex={-1}
                  aria-selected={first + offset === index}
                  aria-disabled={heldByOther(item) !== undefined}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => close(item)}
                >
                  {item.name}
                  {item.ahead ? ` ↑${formatCount(item.ahead)}` : ""}
                  {item.behind ? ` ↓${formatCount(item.behind)}` : ""}
                  {item.heldBy
                    ? ` · ${item.heldBy.name}`
                    : item.name === listing?.defaultBranch
                      ? " · default"
                      : ""}
                  {lastUpdated}
                </button>
              </HoverLabel>
            ))}
          </div>
          {reason && <span>{reason}</span>}
          {choices === undefined && !retry && <span>Loading branches…</span>}
          {choices !== undefined && filtered.length === 0 && <span>No matching branches</span>}
          {filtered.length > visible.length && (
            <span>
              <button
                type="button"
                className="meridian-clickable-word"
                disabled={first === 0}
                onMouseDown={(event) => event.preventDefault()}
                onClick={() => setIndex(first - BRANCH_ROWS)}
              >
                Previous
              </button>{" "}
              Showing {formatCount(visible.length)} of {formatCount(filtered.length)} branches{" "}
              <button
                type="button"
                className="meridian-clickable-word"
                disabled={first + BRANCH_ROWS >= filtered.length}
                onMouseDown={(event) => event.preventDefault()}
                onClick={() => setIndex(first + BRANCH_ROWS)}
              >
                Next
              </button>
            </span>
          )}
        </div>
      )}
    </div>
  );
}
