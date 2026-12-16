import { Fragment, useEffect, useId, useLayoutEffect, useRef, useState } from "react";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { revealInColumn } from "#renderer/lib/scroll/chokepoint.js";
import { draftLineIn } from "../../draft-line/caret.js";
import { type CommandListEntry, isDeclaredUnavailable } from "../entries.js";
import type { LineChoice } from "../hooks/useCommandListTrigger.js";
import { CommandListRow } from "./CommandListRow.js";

/** One keyboard cursor and one activation path for every source, including argument completions. */
export function CommandListPopover(props: {
  readonly region: React.RefObject<HTMLElement | null>;
  readonly lineChoice: LineChoice;
  readonly entries: readonly CommandListEntry[];
  readonly text: string;
  readonly label?: string;
  readonly onPick: (entry: CommandListEntry, completeOnly: boolean) => void;
  readonly children: React.ReactNode;
}): React.JSX.Element | null {
  const { region, lineChoice, entries, text, onPick } = props;
  const id = useId();
  const list = useRef<HTMLUListElement | null>(null);
  const scrollbar = useDrawOverlayScrollbar<HTMLDivElement>();
  const [highlight, setHighlight] = useState<{ key: string; text: string }>();
  const choices = entries.filter((entry) => !isDeclaredUnavailable(entry));
  const active =
    (highlight?.text === text ? choices.find((entry) => entry.key === highlight.key) : undefined) ??
    choices[0];
  const activeIndex = active === undefined ? -1 : entries.indexOf(active);
  const current = activeIndex === -1 ? undefined : rowId(id, activeIndex);
  const move = (event: Pick<KeyboardEvent, "key">): boolean => {
    if (active === undefined) return false;
    if (event.key === "Enter" || event.key === "Tab") {
      if (
        event.key === "Enter" &&
        ((active.source === "argument" && active.text.trimEnd() === text.trimEnd()) ||
          (active.source === "provider" && text === "/" + active.name))
      )
        return false;
      onPick(active, event.key === "Tab");
      return true;
    }
    if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return false;
    const next =
      (choices.indexOf(active) + (event.key === "ArrowDown" ? 1 : -1) + choices.length) %
      choices.length;
    const row = choices[next];
    if (row !== undefined) setHighlight({ text, key: row.key });
    return true;
  };
  useLayoutEffect(() => {
    lineChoice.current = move;
    return () => {
      lineChoice.current = undefined;
    };
  });
  useEffect(() => {
    const element = region.current;
    const holder = list.current;
    if (element === null || holder === null) return;
    const line = draftLineIn(element);
    if (line === null) return;
    line.setAttribute("aria-controls", id);
    line.setAttribute("aria-autocomplete", "list");
    if (current !== undefined) {
      line.setAttribute("aria-activedescendant", current);
      const option = holder.ownerDocument.getElementById(current);
      const parent = holder.parentElement;
      if (parent !== null && option !== null) revealInColumn(parent, option, "row-reveal");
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
        <div className="meridian-command-discovery__scroller" ref={scrollbar}>
          <ul
            className="meridian-command-discovery__list"
            id={id}
            ref={list}
            role="listbox"
            aria-label={props.label ?? "Commands"}
            aria-activedescendant={current}
          >
            {entries.map((entry, index) => (
              <Fragment key={entry.key}>
                {entry.group !== undefined && entry.group !== entries[index - 1]?.group ? (
                  <li className="meridian-command-discovery__heading" role="presentation">
                    {entry.group}
                  </li>
                ) : null}
                <CommandListRow
                  entry={entry}
                  isActive={entry === active}
                  rowElementId={rowId(id, index)}
                  onSelect={() => {
                    if (entry !== active) setHighlight({ key: entry.key, text });
                  }}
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

function rowId(id: string, index: number): string {
  return id + "-row-" + String(index);
}
