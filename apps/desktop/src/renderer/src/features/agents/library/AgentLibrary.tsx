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
import { isEditableTarget } from "#renderer/lib/editable-target.js";
import { formatCount, quantity } from "#renderer/lib/wire/figures.js";
import { pickFolder } from "#renderer/services/daemon/folder.js";
import { importDefinitions } from "#renderer/services/daemon/definitions.js";
import { toolLabels } from "#renderer/lib/tool-labels.js";
import { useCallbackTools } from "#renderer/services/daemon/hooks/useCallbackTools.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { AgentDefinitionReading } from "#renderer/store/agents/hooks/useAgentDefinitions.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { AgentCard } from "./components/AgentCard.js";
import { matchesDefinition, toggleSelection } from "./view.js";
import "./AgentLibrary.css";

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
  );
  const labels = useMemo(
    () => toolLabels(callbacks.kind === "loaded" ? callbacks.value : []),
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
  const live = filtered.filter((entry) => !entry.orphaned);
  const gone = filtered.filter((entry) => entry.orphaned);
  const all = list?.definitions.filter((entry) => !entry.orphaned) ?? [];
  const selected = all
    .filter((entry) => selection?.has(entry.definitionId))
    .map((entry) => entry.definitionId);
  const allSelected = live.length > 0 && live.every((entry) => selection?.has(entry.definitionId));
  const active = live.find((entry) => entry.definitionId === focus) ?? live[0];
  const now = useRelativeTimesNow(
    clock,
    live.flatMap((entry) => list?.lastUsedAt?.[entry.definitionId] ?? []),
  );
  useLayoutEffect(() => {
    if (props.returnTo === undefined || list === undefined) return;
    const target = Array.from(
      grid.current?.querySelectorAll<HTMLButtonElement>("[data-open-agent]") ?? [],
    ).find((button) => button.dataset["openAgent"] === props.returnTo);
    if (target !== undefined) {
      target.focus();
      props.onFocused();
    }
  }, [list, props.returnTo, props.onFocused]);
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
    const rows = Array.from(
      grid.current?.querySelectorAll<HTMLButtonElement>("[data-open-agent]") ?? [],
    );
    const index = rows.findIndex((button) => button === event.target);
    if (
      !rows.length ||
      (index < 0 &&
        (event.target !== search.current || (event.key !== "ArrowUp" && event.key !== "ArrowDown")))
    )
      return;
    const top = rows[0]?.closest("li")?.offsetTop;
    const step = rows.findIndex((row) => row.closest("li")?.offsetTop !== top);
    let next: number;
    switch (event.key) {
      case "Home":
        next = 0;
        break;
      case "End":
        next = rows.length - 1;
        break;
      case "ArrowUp":
        next = index < 0 ? rows.length - 1 : index - (step < 0 ? rows.length : step);
        break;
      case "ArrowDown":
        next = index < 0 ? 0 : index + (step < 0 ? rows.length : step);
        break;
      case "ArrowLeft":
        if (index < 0) return;
        next = index - 1;
        break;
      case "ArrowRight":
        if (index < 0) return;
        next = index + 1;
        break;
      default:
        return;
    }
    event.preventDefault();
    rows[Math.min(rows.length - 1, Math.max(0, next))]?.focus();
  });

  async function transfer(ids?: readonly AgentDefinitionId[]): Promise<void> {
    if (busy) return;
    setBusy(true);
    setFailure(undefined);
    try {
      const choice = await pickFolder(bridge);
      if (choice.status === "refused") {
        setFailure(refusedActWords("choose a folder", choice.refusal));
        return;
      }
      if (choice.value === null) return;
      const folder = choice.value.ref;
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
    const { definitionId } = entry;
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
        onDuplicate={() => props.onNew(entry)}
        onExport={() => {
          void transfer([definitionId]);
        }}
        onSelect={(range) => {
          if (selection === undefined) return;
          setSelection(toggleSelection(live, definitionId, selection, range ? anchor : undefined));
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
            {all.length > 0 && selection === undefined && (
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
              <div className="meridian-agent-question">
                {skips.map((file) => (
                  <CatalogFailure key={file} words={`${file} · not a sidekick definition`} />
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
                      allSelected
                        ? new Set()
                        : new Set([...selected, ...live.map((row) => row.definitionId)]),
                    );
                    setAnchor(undefined);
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
      {selection !== undefined && (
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
