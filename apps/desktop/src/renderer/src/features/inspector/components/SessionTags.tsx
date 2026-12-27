import { Combobox } from "@base-ui/react/combobox";
import { useRef, useState } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { Tag } from "@ai-sidekicks/contracts/tag";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { OverlayComboboxPopup } from "#renderer/components/OverlayPopups/OverlayComboboxPopup.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useRowWindow, type RowWindow } from "#renderer/hooks/useRowWindow.js";
import { failedActWords, refusedActWords } from "#renderer/lib/code-words.js";
import { rootFontSizePx } from "#renderer/lib/root-font-size.js";
import { WINDOWED_ROW_INDEX_ATTRIBUTE } from "#renderer/lib/windowed-row-markers.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { tagProblem } from "#renderer/services/daemon/session/tags.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import {
  BOUNDED_ENUMERATION_HEIGHT_REM,
  ENUMERATION_ROW_HEIGHT_REM,
} from "#renderer/styles/palette.js";
import { useTagSuggestions } from "../hooks/useTagSuggestions.js";
import "./SessionTags.css";

/** The context feed supplies the chips, including edits made by an agent or another window. */
export function SessionTags({
  session,
  sessionId,
  tags,
}: {
  readonly session: SessionStore;
  readonly sessionId: SessionId;
  readonly tags: readonly Tag[];
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const [query, setQuery] = useState("");
  const [open, setOpen] = useState(false);
  const [failure, setFailure] = useState<string>();
  const [busy, setBusy] = useState(false);
  const input = useRef<HTMLInputElement>(null);
  const rowWindow = useRef<RowWindow>(null);
  const { suggestions, state, read } = useTagSuggestions(session, sessionId, tags, query, open);
  const showing = open && suggestions.length > 0;

  async function change(tag: Tag, remove: boolean): Promise<void> {
    if (busy || tag === "") return;
    const problem = remove ? undefined : tagProblem(tag);
    if (problem) {
      setFailure(failedActWords("add tag", problem));
      return;
    }
    setBusy(true);
    setFailure(undefined);
    const result = await callDaemon(bridge, remove ? "session.tag.remove" : "session.tag.add", {
      sessionId,
      tag,
    });
    setBusy(false);
    if (result.status === "refused") {
      setFailure(refusedActWords(remove ? "remove tag" : "add tag", result.refusal));
    } else if (!remove) {
      setQuery("");
    }
  }

  return (
    <div className="meridian-inspector__tags">
      {tags.map((tag) => (
        <Chip
          key={tag}
          label={tag}
          action={
            <HoverLabel text={"Remove tag " + tag} textRole="name">
              <button
                type="button"
                className="meridian-disclosure-trigger"
                disabled={busy}
                onClick={() => {
                  input.current?.focus();
                  void change(tag, true);
                }}
              >
                <Glyph name="close" />
              </button>
            </HoverLabel>
          }
        />
      ))}
      <form
        className="meridian-inspector__add-tag"
        onBlur={(event) => {
          if (!showing && !event.currentTarget.contains(event.relatedTarget)) setOpen(false);
        }}
        onSubmit={(event) => {
          event.preventDefault();
          void change(query, false);
        }}
      >
        {/* The combobox adds a second input. Keep Enter submitting free text when no
            suggestion is highlighted. */}
        <button type="submit" hidden disabled={busy}>
          Add tag
        </button>
        <Combobox.Root<string>
          items={suggestions}
          open={showing}
          onOpenChange={setOpen}
          filter={null}
          virtualized
          readOnly={busy}
          highlightItemOnHover={false}
          value={null}
          inputValue={query}
          onInputValueChange={(next, details) => {
            if (details.reason === "input-change") {
              setQuery(next);
              setOpen(true);
              setFailure(undefined);
            }
          }}
          onValueChange={(tag) => {
            if (tag !== null) void change(tag, false);
          }}
          onItemHighlighted={(tag, details) => {
            if (tag === undefined || details.reason === "pointer") return;
            queueMicrotask(() => rowWindow.current?.revealRow(details.index));
          }}
        >
          <Combobox.Input
            ref={input}
            className="meridian-form__input"
            aria-label="Add tag"
            placeholder="Add tag"
            autoComplete="off"
            spellCheck={false}
            onFocus={() => setOpen(true)}
            onKeyDown={(event) => {
              if (event.nativeEvent.isComposing) return;
              if (event.key === " ") event.preventDefault();
              if (event.key === "Escape") {
                event.preventDefault();
                event.stopPropagation();
                setQuery("");
                setOpen(false);
                setFailure(undefined);
              }
            }}
          />
          <OverlayComboboxPopup className="meridian-inspector__tag-popup">
            <TagOptions key={query} tags={suggestions} rowWindow={rowWindow} />
          </OverlayComboboxPopup>
        </Combobox.Root>
        {state.kind === "failed" ? (
          <InlineRefusal
            code={state.refusal.code}
            detail={refusedActWords("load tag suggestions", state.refusal)}
            attempt={state.refusal}
            isQuiet
            onTryAgain={
              state.retryStanding === "spent"
                ? () => {
                    input.current?.focus();
                    read?.refresh("user-request");
                  }
                : undefined
            }
          />
        ) : null}
        {failure ? <AnnouncedLine element="div" politeness="assertive" words={failure} /> : null}
      </form>
    </div>
  );
}

function TagOptions({
  tags,
  rowWindow,
}: {
  readonly tags: readonly Tag[];
  readonly rowWindow: React.Ref<RowWindow | null>;
}): React.JSX.Element {
  const scroll = useRef<HTMLDivElement>(null);
  const scrollbar = useDrawOverlayScrollbar(scroll);
  const owner = useOwnerWindow();
  const { virtualizer } = useRowWindow({
    clock: useBridgeClock(),
    rowCount: tags.length,
    getScrollElement: () => scroll.current,
    estimateRowHeightPx: () => ENUMERATION_ROW_HEIGHT_REM * rootFontSizePx(owner.document),
    initialViewportHeightPx: BOUNDED_ENUMERATION_HEIGHT_REM * rootFontSizePx(owner.document),
    overscanRows: 2,
    rowWindowRef: rowWindow,
  });
  return (
    <div ref={scrollbar} className="meridian-inspector__tag-scroll">
      <Combobox.List
        className="meridian-inspector__tag-list"
        aria-label="Tags in use"
        style={{ blockSize: virtualizer.getTotalSize() }}
      >
        {virtualizer.getVirtualItems().map(({ index, start }) => {
          const tag = tags[index];
          if (tag === undefined) return null;
          return (
            <Combobox.Item
              key={tag}
              value={tag}
              index={index}
              className="meridian-inspector__tag-option"
              aria-posinset={index + 1}
              aria-setsize={tags.length}
              ref={virtualizer.measureElement}
              {...{ [WINDOWED_ROW_INDEX_ATTRIBUTE]: index }}
              style={{ transform: "translateY(" + String(start) + "px)" }}
            >
              {tag}
            </Combobox.Item>
          );
        })}
      </Combobox.List>
    </div>
  );
}
