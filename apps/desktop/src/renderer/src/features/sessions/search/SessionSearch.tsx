import { Dialog } from "@base-ui/react/dialog";
import { Fragment, useMemo } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { MissingTargetLine } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useListHighlight } from "#renderer/hooks/useListHighlight.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { listedSessionName } from "#renderer/store/session/directory/display-title.js";
import { useSessionSearch } from "./hooks/useSessionSearch.js";
import "./SessionSearch.css";

/** Search messages, tools, titles, groups and tags across active and archived sessions. */
export function SessionSearch({
  bridge,
  frameStore,
}: Pick<ScreenContext, "bridge" | "frameStore">): React.JSX.Element | null {
  const search = useSessionSearch(bridge, frameStore);
  const { directory } = useAttention();
  const groups = useMemo(() => {
    let index = 0;
    return (
      search.page?.groups.map((group) => {
        // Title and tag hits can share the start-of-log cursor. Only siblings at that
        // cursor need an ordinal, so pruning another message leaves this hit in place.
        const occurrences = new Map<string, number>();
        return {
          ...group,
          firstIndex: index,
          hits: group.hits.map((hit) => {
            const ordinal = occurrences.get(hit.cursor) ?? 0;
            occurrences.set(hit.cursor, ordinal + 1);
            return {
              hit,
              sessionId: group.sessionId,
              index: index++,
              key: structuralKey([group.sessionId, hit.cursor, String(ordinal)]),
            };
          }),
        };
      }) ?? []
    );
  }, [search.page]);
  const rows = groups.flatMap((group) => group.hits);
  const { id, scroll, active, current, rowId, highlight, move } = useListHighlight(
    search.open && search.page ? "session-search" : undefined,
    rows,
    search.searching ? [] : rows,
  );
  if (!search.open) return null;

  function onKeyDown(event: React.KeyboardEvent): void {
    if (event.defaultPrevented || event.nativeEvent.isComposing || event.altKey || event.shiftKey)
      return;
    if (event.key === "Enter" && active) {
      search.visit(
        active.sessionId,
        active.hit,
        event.getModifierState(HOST_KEYBOARD_CONVENTION.applicationModifier),
      );
    } else if (event.ctrlKey || event.metaKey || !move(event.key)) return;
    event.preventDefault();
    event.stopPropagation();
  }

  return (
    <Dialog.Root
      modal="trap-focus"
      open
      onOpenChange={(open) => {
        if (!open) search.close();
      }}
    >
      <OverlayDialogPopup
        backdropClassName="meridian-palette__backdrop"
        className="meridian-palette__popup"
        label="Search all sessions"
        initialFocus={search.input}
      >
        <div className="meridian-session-search__field">
          <span className="meridian-session-search__icon">
            <Glyph name="search" />
          </span>
          <input
            role="combobox"
            aria-autocomplete="list"
            aria-controls={id}
            aria-activedescendant={current}
            aria-expanded="true"
            value={search.query}
            onKeyDown={onKeyDown}
            ref={search.input}
            className="meridian-palette__input meridian-session-search__input meridian-focus-inset"
            placeholder="Search all sessions"
            aria-label="Search all sessions"
            onChange={(event) => search.search(event.currentTarget.value)}
          />
        </div>
        {search.searching && (
          <AnnouncedLine
            element="div"
            className="meridian-session-search__empty"
            words="Searching…"
            politeness="polite"
            isBusy
          />
        )}
        {search.failure === undefined ? null : (
          <InlineRefusal
            isQuiet
            code={search.failure.code}
            detail={search.failure.detail}
            attempt={search.failure}
            onTryAgain={search.retry}
          />
        )}
        <div
          ref={scroll}
          className="meridian-palette__list meridian-focus-inset"
          tabIndex={0}
          onKeyDown={onKeyDown}
          role="group"
          aria-label="Search results"
          aria-busy={search.searching}
        >
          <div
            id={id}
            role="listbox"
            aria-label="Matching sessions"
            aria-activedescendant={current}
          >
            {groups.map((group) => (
              <div
                role="group"
                key={structuralKey([group.sessionId, search.searching ? "pending" : "ready"])}
                aria-labelledby={rowId(group.firstIndex) + "-title"}
              >
                <div
                  id={rowId(group.firstIndex) + "-title"}
                  className="meridian-session-search__title"
                >
                  {group.name ?? listedSessionName(directory, group.sessionId) ?? "Untitled"}
                </div>
                {group.hits.map((row) => {
                  const { hit, index } = row;
                  return (
                    <div
                      key={row.key}
                      role="option"
                      id={rowId(index)}
                      aria-selected={row === active}
                      aria-disabled={search.searching || undefined}
                      onMouseDown={(event) => event.preventDefault()}
                      onMouseMove={search.searching ? undefined : () => highlight(row)}
                      className="meridian-session-search__hit"
                      onClick={
                        search.searching
                          ? undefined
                          : (event) => {
                              search.visit(
                                group.sessionId,
                                hit,
                                event.getModifierState(
                                  HOST_KEYBOARD_CONVENTION.applicationModifier,
                                ),
                              );
                            }
                      }
                    >
                      <span className="meridian-session-search__line">
                        {hit.matchRanges.map(({ start, end }, position, ranges) => (
                          <Fragment key={start}>
                            {hit.line.slice(ranges[position - 1]?.end ?? 0, start)}
                            <mark className="meridian-palette__match">
                              {hit.line.slice(start, end)}
                            </mark>
                          </Fragment>
                        ))}
                        {hit.line.slice(hit.matchRanges.at(-1)?.end)}
                      </span>
                      {search.missing?.hit === hit ? (
                        <MissingTargetLine
                          target={search.missing.target}
                          raisedKey={search.missing.raisedKey}
                        />
                      ) : null}
                    </div>
                  );
                })}
              </div>
            ))}
          </div>
          {!search.searching && search.page?.groups.length === 0 ? (
            <AnnouncedLine
              element="div"
              className="meridian-session-search__empty"
              words="No matches"
              politeness="polite"
            />
          ) : null}
        </div>
        <div className="meridian-palette__footer meridian-session-search__footer">
          <span>Filter by tag with tag:billing</span>
          {search.previous === undefined ? null : (
            <button className="meridian-clickable-word" type="button" onClick={search.previous}>
              Previous results
            </button>
          )}
          {search.next === undefined ? null : (
            <button className="meridian-clickable-word" type="button" onClick={search.next}>
              Next results
            </button>
          )}
        </div>
      </OverlayDialogPopup>
    </Dialog.Root>
  );
}
