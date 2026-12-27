import { foldName } from "@ai-sidekicks/contracts/name-fold";
import type {
  MachineFolderListRequest,
  MachineFolderListResponse,
} from "@ai-sidekicks/contracts/repo/folders";
import { useCallback, useEffect, useLayoutEffect, useMemo, useState, useId, useRef } from "react";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { useRowWindow } from "#renderer/hooks/useRowWindow.js";
import { movedRowIndex, WINDOWED_ROW_MOVE_BY_KEY } from "#renderer/hooks/useWindowedRovingIndex.js";
import { isPlainEscape } from "#renderer/lib/editable-target.js";
import { distributionRefusal } from "#renderer/lib/place.js";
import { REFRESH_DEBOUNCE_MS } from "#renderer/lib/reads/refresh/caps.js";
import { rootFontSizePx } from "#renderer/lib/root-font-size.js";
import { WINDOWED_ROW_INDEX_ATTRIBUTE } from "#renderer/lib/windowed-row-markers.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import type { FolderRequest } from "#renderer/services/daemon/hooks/useFolderPicker.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { useMachineName } from "#renderer/services/platform/hooks/useMachineName.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { ENUMERATION_ROW_HEIGHT_REM } from "#renderer/styles/palette.js";
import "./MachineFolderPicker.css";

/** Browse one machine location. Text can narrow a list but cannot supply a path. */
export function MachineFolderPicker({
  request,
}: {
  readonly request: FolderRequest;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const name = useMachineName(bridge.web);
  const clock = useBridgeClock();
  const [location, setLocation] = useState<MachineFolderListRequest>({});
  const [previous, setPrevious] = useState<MachineFolderListRequest>();
  const [hidden, setHidden] = useState(false);
  const [filter, setFilter] = useState("");
  const [active, setActive] = useState(0);
  const input = useRef<HTMLInputElement>(null);
  const id = useId();
  useLayoutEffect(() => {
    input.current?.focus({ preventScroll: true });
  }, [location]);
  const listing = useDaemonRead(
    useCallback(
      (signal: AbortSignal) =>
        callDaemon(
          bridge,
          "machine.folder.list",
          location.top ? location : { ...location, showHidden: hidden },
          { signal },
        ),
      [bridge, location, hidden],
    ),
  );
  const shown = listing.reply?.status === "served" ? listing.reply.value : undefined;
  const folder = shown && !shown.top ? shown : undefined;
  const distro = typeof folder?.place === "object" ? folder.place : undefined;
  const query = folder?.more ? filter : "";
  const [pending, setPending] = useState("");
  useEffect(() => {
    if (!query || query === pending) return;
    const timeout = clock.scheduleTimeout(() => setPending(query), REFRESH_DEBOUNCE_MS);
    return () => clock.cancel(timeout);
  }, [clock, query, pending]);
  // A complete page is filtered locally. Only the machine can find matches past the page limit.
  const search = useMemo(
    () =>
      !folder || !query || query !== pending
        ? undefined
        : (signal: AbortSignal) =>
            callDaemon(
              bridge,
              "machine.folder.list",
              {
                path: folder.path,
                ...(distro ? { place: distro } : {}),
                showHidden: hidden,
                filter: pending,
              },
              { signal },
            ),
    [bridge, distro, folder, hidden, pending, query],
  );
  const narrowed = useDaemonRead(search);
  const { reply, retry } = query ? narrowed : listing;
  const result = reply?.status === "served" ? reply.value : undefined;
  const failure = reply?.status === "refused" ? reply.refusal : undefined;
  const entries = useMemo(() => choices(result, query ? "" : filter), [result, query, filter]);
  const scroller = useRef<HTMLDivElement>(null);
  const scroll = useDrawOverlayScrollbar(scroller);
  const owner = useOwnerWindow();
  const { virtualizer, revealRow } = useRowWindow({
    clock,
    rowCount: entries.length,
    getScrollElement: () => scroller.current,
    estimateRowHeightPx: () => ENUMERATION_ROW_HEIGHT_REM * rootFontSizePx(owner.document),
    overscanRows: 4,
  });
  const highlighted = Math.min(active, entries.length - 1);
  useLayoutEffect(() => {
    if (highlighted >= 0) revealRow(highlighted);
  }, [highlighted, revealRow, entries]);
  const segments = folder?.segments ?? [];
  const parent = segments.at(-2);
  const home =
    folder?.place === "windows"
      ? -1
      : segments.findIndex((segment) => segment.kind === "folder" && segment.home);
  const last = segments.at(-1);
  const placed = request.purpose === "attach" || request.purpose === "preference";
  const path = distro && !placed ? folder?.hostPath : folder?.path;
  function navigate(next: MachineFolderListRequest) {
    setPrevious(folder ? { path: folder.path, ...(distro ? { place: distro } : {}) } : location);
    setLocation(next);
    setFilter("");
    setActive(0);
  }
  function up() {
    if (parent)
      navigate(
        parent.kind === "top"
          ? { top: true }
          : { path: parent.path, ...(distro ? { place: distro } : {}) },
      );
    else if (!shown && previous) navigate(previous);
  }
  function choose() {
    if (!folder || last?.kind !== "folder" || path === undefined || failure) return;
    request.finish({
      name: last.name,
      path,
      ...(distro && placed ? { place: distro } : {}),
    });
  }
  function key(event: React.KeyboardEvent<HTMLInputElement>) {
    if (
      event.nativeEvent.isComposing ||
      event.shiftKey ||
      event.metaKey ||
      event.ctrlKey ||
      event.altKey
    )
      return;
    const direction = WINDOWED_ROW_MOVE_BY_KEY[event.key];
    if (event.key === "Enter") {
      const entry = entries[highlighted];
      if (entry) navigate(entry.target);
    } else if (event.key === "Backspace" && !filter) up();
    else if (
      direction &&
      entries.length &&
      (event.key === "ArrowUp" || event.key === "ArrowDown")
    ) {
      setActive(movedRowIndex(direction, highlighted, entries.length, false));
    } else return;
    event.preventDefault();
    event.stopPropagation();
  }
  return (
    <section
      className="meridian-machine-folders"
      aria-label={`Folders on ${name}`}
      onKeyDown={(event) => {
        if (isPlainEscape(event.nativeEvent)) {
          event.preventDefault();
          event.stopPropagation();
          request.finish(null);
        }
      }}
    >
      <div className="meridian-machine-folders__line">
        <span>
          Folders on <WireFigure value={name} />
        </span>
        <button
          type="button"
          className="meridian-clickable-word"
          onClick={() => request.finish(null)}
        >
          Cancel
        </button>
      </div>
      <nav className="meridian-machine-folders__path" aria-label="Folder path">
        {(parent || (!shown && previous)) && (
          <button type="button" className="meridian-clickable-word" onClick={up}>
            {shown ? "Up" : "Back"}
          </button>
        )}
        {shown?.top && "Drives and distributions"}
        {segments.map((part, index) => {
          if (part.kind === "top")
            return (
              <button
                type="button"
                key="top"
                className="meridian-clickable-word"
                onClick={() => navigate({ top: true })}
              >
                Drives and distributions
              </button>
            );
          if (index < home) return null;
          const first = index === Math.max(home, segments[0]?.kind === "top" ? 1 : 0);
          return (
            <span key={part.path}>
              {first
                ? distro && (
                    <>
                      <WireFigure value={distro.distro} /> ·{" "}
                    </>
                  )
                : " › "}
              <button
                type="button"
                aria-current={last === part ? "location" : undefined}
                className="meridian-clickable-word"
                onClick={() => navigate({ path: part.path, ...(distro ? { place: distro } : {}) })}
              >
                <WireFigure value={part.home ? "~" : part.name} />
              </button>
            </span>
          );
        })}
      </nav>
      <input
        ref={input}
        role="combobox"
        aria-expanded
        aria-autocomplete="list"
        aria-controls={id}
        aria-activedescendant={highlighted < 0 ? undefined : id + "-" + String(highlighted)}
        aria-label="Filter folders"
        className="meridian-palette__input"
        placeholder="Filter folders"
        value={filter}
        onChange={(event) => {
          setFilter(event.currentTarget.value);
          setActive(0);
        }}
        onKeyDown={key}
      />
      <div className="meridian-machine-folders__list" ref={scroll}>
        <div
          id={id}
          role="listbox"
          aria-label="Folders"
          className="meridian-machine-folders__rows"
          style={{ blockSize: virtualizer.getTotalSize() }}
        >
          {virtualizer.getVirtualItems().map((row) => {
            const entry = entries[row.index];
            if (!entry) return null;
            return (
              <button
                key={row.key}
                type="button"
                role="option"
                tabIndex={-1}
                id={id + "-" + String(row.index)}
                aria-selected={row.index === highlighted}
                aria-posinset={row.index + 1}
                aria-setsize={entries.length}
                className="meridian-machine-folders__row"
                {...{ [WINDOWED_ROW_INDEX_ATTRIBUTE]: row.index }}
                ref={virtualizer.measureElement}
                style={{ transform: `translateY(${String(row.start)}px)` }}
                onClick={() => navigate(entry.target)}
              >
                <WireFigure value={entry.name} truncate />
                {entry.repository && <span>repository</span>}
              </button>
            );
          })}
        </div>
        {reply === undefined ? (
          <LoadingNotice clock={clock} placement="inline" title="Loading folders…" />
        ) : failure ? (
          <>
            <InlineRefusal
              code={failure.code}
              detail={distributionRefusal(failure) ?? failure.detail}
              onTryAgain={retry}
              attempt={failure}
              isQuiet
            />
            {failure.code === "repoMount.distributionNeedsWsl2" && failure.distro !== undefined && (
              <code>wsl --set-version {failure.distro} 2</code>
            )}
          </>
        ) : entries.length === 0 ? (
          filter ? (
            "No matching folders"
          ) : (
            "No folders here"
          )
        ) : null}
      </div>
      {result && !result.top && result.more && <span>Filter to see more folders.</span>}
      {folder && path === undefined && (
        <span>Windows can’t use this folder name. Choose another folder.</span>
      )}
      <div className="meridian-machine-folders__line">
        {!shown?.top && (
          <label>
            <input
              type="checkbox"
              checked={hidden}
              onChange={(event) => {
                setHidden(event.currentTarget.checked);
                setActive(0);
              }}
            />{" "}
            Show hidden folders
          </label>
        )}
        <button
          type="button"
          className="meridian-action-button meridian-action-button--compact meridian-accent-fill"
          disabled={!folder || path === undefined || failure !== undefined}
          onClick={choose}
        >
          Open this folder
        </button>
      </div>
    </section>
  );
}

interface Choice {
  readonly name: string;
  readonly target: MachineFolderListRequest;
  readonly repository: boolean;
}

function choices(listing: MachineFolderListResponse | undefined, filter: string): Choice[] {
  if (!listing) return [];
  const query = foldName(filter);
  if (listing.top) {
    return listing.entries
      .map(
        (entry): Choice =>
          entry.kind === "drive"
            ? { name: entry.path, target: { path: entry.path }, repository: false }
            : {
                name: entry.place.distro + " (WSL)",
                target: { place: entry.place },
                repository: false,
              },
      )
      .filter((row) => foldName(row.name).includes(query));
  }
  const place = typeof listing.place === "object" ? { place: listing.place } : {};
  return listing.entries
    .filter((entry) => !query || foldName(entry.name).includes(query))
    .map((entry) => ({
      name: entry.name,
      target: { path: entry.path, ...place },
      repository: entry.isRepository,
    }));
}
