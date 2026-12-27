import { refusedActWords } from "#renderer/lib/code-words.js";
import { useLayoutEffect, useMemo, useRef, useState } from "react";
import type {
  AgentDefinitionId,
  AgentDefinitionListEntry,
} from "@ai-sidekicks/contracts/agent/definition";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { CatalogList } from "#renderer/components/CatalogList/CatalogList.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useDestinationKeys } from "#renderer/store/window/hooks/useDestinationKeys.js";
import { useRelativeTimesNow } from "#renderer/hooks/useRelativeTimesNow.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { isEditableTarget } from "#renderer/lib/editable-target.js";
import { formatCount, quantity } from "#renderer/lib/wire/figures.js";
import { useFolderPicker } from "#renderer/services/daemon/hooks/useFolderPicker.js";
import { folderPathInput } from "#renderer/services/daemon/folder.js";
import { importDefinitions } from "#renderer/services/daemon/definitions.js";
import { useCallbackTools } from "#renderer/services/daemon/hooks/useCallbackTools.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { AgentDefinitionReading } from "#renderer/store/agents/hooks/useAgentDefinitions.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { AgentCard } from "./components/AgentCard.js";
import { definitionChanged } from "../definitions/selection.js";
import { callbackSearchLabels, matchesDefinition, toggleSelection } from "./view.js";
import "./AgentLibrary.css";

// Search every installed binding without a session or any server credentials.
const LIBRARY_TOOLS = { providers: [], servers: [], serversComplete: false, saved: [] };

/** Live definitions stay in their chosen order. Only export makes selection available. */
export function AgentLibrary(props: {
  readonly reading: AgentDefinitionReading;
  readonly frameStore: WindowStore;
  readonly query: string;
  readonly onSearch: (query: string) => void;
  readonly onNew: (source?: AgentDefinitionListEntry) => void;
  readonly returnTo: string | undefined;
  readonly onFocused: () => void;
}): React.JSX.Element {
  const { reading, query, frameStore } = props;
  const { state } = reading;
  const clock = useClock();
  const bridge = usePlatformBridge();
  const picker = useFolderPicker(bridge);
  const sections = useProviderSections();
  const grid = useRef<HTMLUListElement>(null);
  const search = useRef<HTMLInputElement>(null);
  const [selection, setSelection] = useState<ReadonlySet<AgentDefinitionId>>();
  const [anchor, setAnchor] = useState<AgentDefinitionId>();
  const [focus, setFocus] = useState<string | undefined>(props.returnTo);
  // Keep the selected revision even if the card moves into or out of File gone.
  const [asking, setAsking] = useState<AgentDefinitionListEntry>();
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
  const [skips, setSkips] = useState<readonly string[]>([]);
  const [deleting, setDeleting] = useState<readonly AgentDefinitionId[]>();
  const list = state.status === "served" ? state : undefined;
  const count = list?.definitions.length;
  const { state: callbacks } = useCallbackTools(
    bridge,
    clock,
    list?.definitions.some((entry) => !!entry.toolAllowlist?.length) === true,
    LIBRARY_TOOLS,
  );
  const labels = useMemo(
    () => callbackSearchLabels(callbacks.kind === "loaded" ? callbacks.value : []),
    [callbacks],
  );
  const filtered = useMemo(() => {
    const matches =
      list?.definitions.filter((entry) => matchesDefinition(entry, query, sections, labels)) ?? [];
    if (deleting === undefined) return matches;
    const order = new Map(deleting.map((id, index) => [id, index]));
    return matches.toSorted(
      (left, right) =>
        (order.get(left.definitionId) ?? order.size) -
        (order.get(right.definitionId) ?? order.size),
    );
  }, [list, query, sections, labels, deleting]);
  const { live, gone, visible } = useMemo(() => {
    const live = filtered.filter((entry) => !entry.orphaned);
    return {
      live,
      gone: filtered.filter((entry) => entry.orphaned),
      visible: new Map(live.map((entry) => [entry.definitionId, entry])),
    };
  }, [filtered]);
  const latestVisible = useLatestRef(visible);
  const selected = useMemo(
    () =>
      selection === undefined
        ? []
        : live
            .filter((entry) => selection.has(entry.definitionId))
            .map((entry) => entry.definitionId),
    [live, selection],
  );
  const allSelected = live.length > 0 && selected.length === live.length;
  useLayoutEffect(() => {
    if (list === undefined || selection === undefined) return;
    if (selected.length !== selection.size) setSelection(new Set(selected));
    if (anchor !== undefined && !visible.has(anchor)) setAnchor(undefined);
  }, [list, selection, selected, anchor, visible]);
  const activeIndex = Math.max(
    0,
    live.findIndex((entry) => entry.definitionId === focus),
  );
  const active = live[activeIndex];
  const now = useRelativeTimesNow(
    clock,
    live.flatMap((entry) => list?.lastUsedAt?.[entry.definitionId] ?? []),
  );
  useLayoutEffect(() => {
    if (props.returnTo === undefined || list === undefined) return;
    const index = live.findIndex((entry) => entry.definitionId === props.returnTo);
    const target =
      grid.current?.children[index]?.querySelector<HTMLButtonElement>("[data-open-agent]");
    if (target) {
      target.focus();
      props.onFocused();
    }
  }, [list, live, props.returnTo, props.onFocused]);
  function leaveSelection(): void {
    setSelection(undefined);
    setAnchor(undefined);
  }
  useDestinationKeys(frameStore, (event) => {
    if (event.ctrlKey || event.metaKey || event.shiftKey || busy) return;
    if (event.key === "Escape" && selection !== undefined) {
      event.preventDefault();
      leaveSelection();
      return;
    }
    if (event.key === "/" && !isEditableTarget(event.target)) {
      event.preventDefault();
      search.current?.select();
      return;
    }
    if (event.key !== "Home" && event.key !== "End" && !event.key.startsWith("Arrow")) return;
    const rows = grid.current?.children;
    if (!rows?.length) return;
    const opener = (index: number) =>
      rows[index]?.querySelector<HTMLButtonElement>("[data-open-agent]");
    const fromSearch = event.target === search.current;
    if (
      fromSearch
        ? event.key !== "ArrowUp" && event.key !== "ArrowDown"
        : event.target !== opener(activeIndex)
    )
      return;
    let next: number;
    switch (event.key) {
      case "Home":
        next = 0;
        break;
      case "End":
        next = rows.length - 1;
        break;
      case "ArrowUp":
      case "ArrowDown": {
        const up = event.key === "ArrowUp";
        if (fromSearch) {
          next = up ? rows.length - 1 : 0;
          break;
        }
        const top = rows[0]?.getBoundingClientRect().top;
        let columns = 1;
        while (columns < rows.length && rows[columns]?.getBoundingClientRect().top === top)
          columns++;
        next = activeIndex + (up ? -columns : columns);
        break;
      }
      case "ArrowLeft":
        next = activeIndex - 1;
        break;
      case "ArrowRight":
        next = activeIndex + 1;
        break;
      default:
        return;
    }
    event.preventDefault();
    opener(Math.min(rows.length - 1, Math.max(0, next)))?.focus();
  });

  async function transfer(ids?: readonly AgentDefinitionId[]): Promise<void> {
    if (busy) return;
    setBusy(true);
    setFailure(undefined);
    try {
      const choice = await picker.pick();
      if (choice.status === "refused") {
        setFailure(refusedActWords("choose a folder", choice.refusal));
        return;
      }
      if (choice.value === null) return;
      const folder = folderPathInput(choice.value);
      let title: string;
      if (ids === undefined) {
        const reply = await importDefinitions(bridge, { folder });
        if (reply.status === "committedWithoutDetails") {
          setSkips([]);
          setFailure("Couldn't load import details · Check the library before importing again");
          return;
        }
        if (reply.status === "refused") {
          setFailure(refusedActWords("import sidekicks", reply.refusal));
          return;
        }
        setSkips(reply.value.skipped.map((file) => file.fileName));
        title = `Imported ${quantity(reply.value.definitions.length, "sidekick")}`;
      } else {
        const [first, ...rest] = ids;
        if (first === undefined) return;
        if (
          ids.some((id) => {
            const original = visible.get(id);
            return (
              original === undefined || definitionChanged(original, latestVisible.current.get(id))
            );
          })
        ) {
          setFailure("The selection changed · Check the sidekicks and export again");
          return;
        }
        const reply = await callDaemon(bridge, "agent.definition.export", {
          folder,
          definitionIds: [first, ...rest],
        });
        if (reply.status === "refused") {
          setFailure(refusedActWords("export sidekicks", reply.refusal));
          return;
        }
        title = `Exported ${quantity(reply.value.exportedCount, "sidekick")}`;
        leaveSelection();
      }
      frameStore.showToast({ title, ink: "settled", leaving: { kind: "fade" } });
    } finally {
      setBusy(false);
    }
  }

  function card(entry: AgentDefinitionListEntry): React.JSX.Element {
    const { definitionId, copyName } = entry;
    return (
      <AgentCard
        key={definitionId}
        entry={entry}
        usage={list?.workflowUsage?.[definitionId]}
        lastUsed={list?.lastUsedAt?.[definitionId]}
        now={now}
        active={entry === active}
        selected={selection?.has(definitionId)}
        asking={asking?.definitionId === definitionId ? asking : undefined}
        busy={busy}
        onBusy={(pending) => {
          setBusy(pending);
          setDeleting(
            pending && asking?.definitionId === entry.definitionId
              ? list?.definitions.map((row) => row.definitionId)
              : undefined,
          );
        }}
        onDelete={(ask) => setAsking(ask ? entry : undefined)}
        onFocus={() => setFocus(definitionId)}
        onOpen={() => frameStore.navigate({ kind: "sidekicks", definition: "saved", definitionId })}
        onDuplicate={copyName === undefined ? undefined : () => props.onNew(entry)}
        onExport={() => {
          void transfer([definitionId]);
        }}
        onSelect={(range) => {
          if (selection === undefined) return;
          const next = toggleSelection(live, definitionId, selection, range ? anchor : undefined);
          setSelection(next);
          setAnchor(definitionId);
        }}
      />
    );
  }
  return (
    <>
      <CatalogList
        title="Sidekicks"
        count={count}
        query={query}
        searchRef={search}
        searchLabel="Search sidekicks"
        onSearch={props.onSearch}
        onBrowse={() => frameStore.navigate({ kind: "sidekicks-plugins" })}
        onNew={() => props.onNew()}
        newLabel="New sidekick"
        emptyIcon="agent"
        emptyTitle="No sidekicks yet"
        emptyDetail="Save instructions and a model for use in sessions and workflows"
        busy={busy}
        actions={
          <>
            <button
              type="button"
              className="meridian-action-button meridian-action-button--compact meridian-action-button--raised"
              disabled={busy}
              onClick={() => {
                void transfer();
              }}
            >
              <span className="meridian-agent-import">
                <Glyph name="arrow-up" />
              </span>
              Import
            </button>
            {live.length > 0 && selection === undefined && (
              <button
                type="button"
                className="meridian-action-button meridian-action-button--compact meridian-action-button--raised"
                disabled={busy}
                onClick={() => {
                  setAsking(undefined);
                  setSelection(new Set());
                }}
              >
                <Glyph name="arrow-up" />
                Export
              </button>
            )}
          </>
        }
        notices={
          <>
            {failure !== undefined && <CatalogFailure words={failure} />}
            {reading.orderRefusal && (
              <CatalogFailure words={refusedActWords("save ordering", reading.orderRefusal)} />
            )}
            {skips.length > 0 && (
              <div className="meridian-agent-question meridian-agent-skipped">
                {skips.map((file, index) => (
                  <CatalogFailure
                    key={`${index}:${file}`}
                    words={`${file === file.trim() && !/[\r\n\t]/u.test(file) ? file : JSON.stringify(file)} · not a sidekick definition`}
                  />
                ))}
                <button
                  type="button"
                  className="meridian-clickable-word"
                  onClick={() => setSkips([])}
                >
                  Dismiss
                </button>
              </div>
            )}
          </>
        }
      >
        {state.status === "reading" ? (
          <>
            <LoadingNotice clock={clock} title="Loading…" />
            <div aria-hidden className="meridian-agent-grid">
              <span className="meridian-agent-skeleton" />
              <span className="meridian-agent-skeleton" />
            </div>
          </>
        ) : state.status === "failed" ? (
          <CatalogFailure
            words={refusedActWords("load sidekicks", state.refusal)}
            retry={state.retryStanding === "spent" ? reading.readAgain : undefined}
          />
        ) : (
          <>
            <div className="meridian-agent-inline meridian-agent-caption">
              <button
                type="button"
                className="meridian-clickable-word"
                disabled={busy}
                onClick={reading.toggleOrder}
              >
                ordered by {reading.byLastUsed ? "last used" : "name"}
              </button>
              {filtered.length !== count && (
                <span>
                  {formatCount(filtered.length)} of {formatCount(state.definitions.length)} match
                </span>
              )}
              {selection !== undefined && (
                <button
                  type="button"
                  className="meridian-link-button"
                  disabled={busy || live.length === 0}
                  onClick={() => {
                    setSelection(
                      allSelected ? new Set() : new Set(live.map((row) => row.definitionId)),
                    );
                    setAnchor(allSelected ? undefined : live.at(-1)?.definitionId);
                  }}
                >
                  {allSelected ? "Select none" : "Select all"}
                </button>
              )}
            </div>
            {filtered.length === 0 && (
              <AnnouncedLine
                element="p"
                politeness="polite"
                words={`No sidekicks match “${query}”`}
              />
            )}
            <ul className="meridian-agent-grid" aria-label="Saved sidekicks" ref={grid}>
              {live.map(card)}
            </ul>
            {gone.length > 0 && (
              <>
                <h2>File gone</h2>
                <ul className="meridian-agent-grid">{gone.map(card)}</ul>
              </>
            )}
          </>
        )}
      </CatalogList>
      {list !== undefined && selection !== undefined && (
        <footer className="meridian-agent-export">
          <span>{formatCount(selected.length)} selected</span>
          <button
            type="button"
            className="meridian-action-button meridian-action-button--compact meridian-action-button--raised"
            disabled={!selected.length || busy}
            onClick={() => {
              void transfer(selected);
            }}
          >
            Export
          </button>
          <button
            type="button"
            disabled={busy}
            className="meridian-clickable-word"
            onClick={leaveSelection}
          >
            Cancel
          </button>
        </footer>
      )}
    </>
  );
}
