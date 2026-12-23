import { Combobox } from "@base-ui/react/combobox";
import { Dialog } from "@base-ui/react/dialog";
import { Fragment, useMemo } from "react";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { MissingTargetLine } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import { OverlayDialogPopup } from "#renderer/components/OverlayPopups/OverlayDialogPopup.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/lib/chord/convention/selection.js";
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
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>();
  const groups = useMemo(
    () =>
      search.page?.groups.map((group) => ({
        value: group.sessionId,
        items: group.hits.map((_, index) => group.sessionId + "/" + String(index)),
      })) ?? [],
    [search.page],
  );
  if (!search.open) return null;

  return (
    <Combobox.Root items={groups} inline open autoHighlight filter={null} inputValue={search.query}>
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
            <Combobox.Input
              ref={search.input}
              className="meridian-palette__input meridian-session-search__input meridian-focus-inset"
              placeholder="Search all sessions"
              aria-label="Search all sessions"
              onChange={(event) => search.search(event.currentTarget.value)}
            />
          </div>
          {search.failure === undefined ? null : (
            <InlineRefusal
              code={search.failure.code}
              detail={
                search.page === undefined ? "Couldn't search sessions" : "Couldn't open session"
              }
              attempt={search.failure}
              onTryAgain={search.retry}
            />
          )}
          <div
            ref={scroll}
            className="meridian-palette__list meridian-focus-inset"
            tabIndex={0}
            role="group"
            aria-label="Search results"
          >
            <Combobox.List aria-label="Matching sessions">
              {search.page?.groups.map((group) => (
                <Combobox.Group key={group.sessionId}>
                  <Combobox.GroupLabel className="meridian-session-search__title">
                    {group.name ?? listedSessionName(directory, group.sessionId) ?? "Untitled"}
                  </Combobox.GroupLabel>
                  {group.hits.map((hit, index) => (
                    <Combobox.Item
                      key={index}
                      value={group.sessionId + "/" + String(index)}
                      className="meridian-session-search__hit"
                      onClick={(event) => {
                        search.visit(
                          group.sessionId,
                          hit,
                          event.getModifierState(HOST_KEYBOARD_CONVENTION.applicationModifier),
                        );
                      }}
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
                    </Combobox.Item>
                  ))}
                </Combobox.Group>
              ))}
            </Combobox.List>
            {search.page?.groups.length === 0 ? (
              <Combobox.Status className="meridian-session-search__empty">
                No matches
              </Combobox.Status>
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
    </Combobox.Root>
  );
}
