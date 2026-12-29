import { Fragment, useLayoutEffect } from "react";
import { useListHighlight } from "#renderer/hooks/useListHighlight.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { draftLineIn } from "../../draft-line/caret.js";
import { commandSpelling, type CommandListEntry, isDeclaredUnavailable } from "../entries.js";
import type { LineChoice } from "../hooks/useCommandListTrigger.js";
import { CommandListRow } from "./CommandListRow.js";

/** One keyboard cursor and one activation path for every source, including argument completions. */
export function CommandListPopover(props: {
  readonly region: React.RefObject<HTMLElement | null>;
  readonly lineChoice: LineChoice;
  readonly entries: readonly CommandListEntry[];
  /** Keep a highlighted path across edits to the same mention, once the new rows confirm it. */
  readonly mention?: {
    readonly draftKey: string;
    readonly start: number;
    readonly pendingEntries: readonly CommandListEntry[] | undefined;
  };
  readonly text: string;
  readonly label?: string;
  readonly blocked?: boolean;
  readonly onPick: (entry: CommandListEntry, completeOnly: boolean) => void;
  readonly children: React.ReactNode;
}): React.JSX.Element | null {
  const { region, lineChoice, text, onPick, mention } = props;
  const pendingEntries = mention?.pendingEntries;
  const entries = pendingEntries ? [...props.entries, ...pendingEntries] : props.entries;
  const choices = props.entries.filter((entry) => !isDeclaredUnavailable(entry));
  // Keep the catalog order and arrow traversal, even when a longer match comes first.
  const exact = choices.find((entry) =>
    entry.source === "skill"
      ? entry.callForm === text
      : (entry.source === "provider" || entry.source === "console") &&
        "/" + commandSpelling(entry, text.slice(1)) === text,
  );
  const scope = mention
    ? structuralKey([mention.draftKey, String(mention.start)])
    : structuralKey([props.label ?? "Commands", exact?.key ?? "", props.blocked ? "blocked" : ""]);
  const { id, scroll, active, current, rowId, highlight, move } = useListHighlight(
    scope,
    entries,
    choices,
    pendingEntries,
    props.blocked ? null : exact,
  );
  const choose = (event: Pick<KeyboardEvent, "key">): boolean => {
    if (event.key === "Enter" || event.key === "Tab") {
      if (active === undefined)
        return mention !== undefined && !!props.children && event.key === "Enter";
      if (
        !mention &&
        event.key === "Enter" &&
        ((active.source === "argument" && active.text.trimEnd() === text.trimEnd()) ||
          (active.source === "provider" && active === exact) ||
          (active.source === "console" && text === "$" + commandSpelling(active, text.slice(1))))
      )
        return false;
      onPick(active, event.key === "Tab");
      return true;
    }
    return move(event.key);
  };
  useLayoutEffect(() => {
    lineChoice.current = choose;
    return () => {
      lineChoice.current = undefined;
    };
  });
  useLayoutEffect(() => {
    const element = region.current;
    if (element === null || !entries.length) return;
    const line = draftLineIn(element);
    if (line === null) return;
    line.setAttribute("aria-controls", id);
    line.setAttribute("aria-autocomplete", "list");
    if (current !== undefined) {
      line.setAttribute("aria-activedescendant", current);
    }
    return () => {
      line.removeAttribute("aria-controls");
      line.removeAttribute("aria-autocomplete");
      line.removeAttribute("aria-activedescendant");
    };
  }, [current, id, region, entries.length]);
  if (entries.length === 0 && !props.children) return null;
  return (
    <div className="meridian-command-discovery">
      {entries.length === 0 ? null : (
        <div className="meridian-command-discovery__scroller" ref={scroll}>
          <ul
            className="meridian-command-discovery__list"
            id={id}
            role="listbox"
            aria-label={props.label ?? "Commands"}
            aria-activedescendant={current}
          >
            {entries.map((entry, index) => (
              <Fragment
                key={structuralKey([
                  entry.key,
                  index >= props.entries.length ? "pending" : "ready",
                ])}
              >
                {entry.group !== undefined && entry.group !== entries[index - 1]?.group ? (
                  <li className="meridian-command-discovery__heading" role="presentation">
                    {entry.group}
                  </li>
                ) : null}
                <CommandListRow
                  entry={entry}
                  isActive={entry === active}
                  isPending={index >= props.entries.length}
                  rowElementId={rowId(index)}
                  onSelect={() => highlight(entry)}
                  onActivate={() => onPick(entry, false)}
                />
              </Fragment>
            ))}
          </ul>
        </div>
      )}
      {props.children}
    </div>
  );
}
