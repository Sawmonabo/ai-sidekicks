import { useCallback, useContext, useState, type ReactNode } from "react";
import type { PluginCatalogListResponse, PluginSummary } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { listedPlugin, type ListedPlugin } from "./catalog.js";
import { PluginRefusal } from "./components/PluginRefusal.js";
import { PageVisibility } from "./hooks/usePluginDetails.js";
import { PLUGINS_PER_PAGE, readPluginCatalog } from "./services/catalog.js";

/** Reserve a scroll range for both marketplace and installed-only pages without mounting their rows. */
export function PluginPages({
  count,
  children,
}: {
  readonly count: number;
  readonly children: RenderPage;
}): React.JSX.Element {
  return (
    <>
      {Array.from({ length: Math.ceil(count / PLUGINS_PER_PAGE) }, (_, index) => {
        const offset = index * PLUGINS_PER_PAGE;
        return (
          <PageWindow key={offset} offset={offset} end={Math.min(count, offset + PLUGINS_PER_PAGE)}>
            {children}
          </PageWindow>
        );
      })}
    </>
  );
}

/** Page zero holds the section boundaries for every page in this search. */
export function CatalogPage({
  blockSize,
  revision,
  provider,
  first,
  search,
  offset,
  installed,
  renderRow,
}: PageProps): React.JSX.Element {
  const clock = useClock();
  const bridge = usePlatformBridge();
  const fetchPage = useCallback(
    (signal: AbortSignal) => readPluginCatalog(bridge, provider, search, offset, signal),
    [bridge, provider, search, offset],
  );
  const { reply, retry } = useDaemonRead(offset ? fetchPage : undefined, revision);
  if (reply?.status === "refused") return <PluginRefusal refusal={reply.refusal} retry={retry} />;
  const page = offset === 0 ? first : reply?.value;
  if (!page) {
    return (
      <div style={{ blockSize }}>
        <LoadingNotice clock={clock} title="Loading plugins…" />
      </div>
    );
  }
  const workspaceStart = first.total - first.sharedWithMeTotal - first.workspaceTotal;
  const sharedStart = first.total - first.sharedWithMeTotal;
  return (
    <ul className="meridian-plugins__rows">
      {page.plugins.map((entry, index) => {
        const position = offset + index;
        const heading =
          entry.section === "workspace" && position === workspaceStart
            ? "Workspace"
            : entry.section === "sharedWithMe" && position === sharedStart
              ? "Shared with me"
              : undefined;
        const row = renderRow(listedPlugin(entry, installed), position);
        return heading === undefined
          ? row
          : [
              <li key={heading} role="presentation">
                <h3>{heading}</h3>
              </li>,
              row,
            ];
      })}
    </ul>
  );
}

type RenderPage = (offset: number, blockSize: string | number, end: number) => ReactNode;

interface PageProps {
  readonly blockSize: number | string;
  readonly revision: number;
  readonly provider: ProviderId;
  readonly first: PluginCatalogListResponse;
  readonly search: string;
  readonly offset: number;
  readonly installed: ReadonlyMap<string, PluginSummary> | undefined;
  readonly renderRow: (plugin: ListedPlugin, position: number) => ReactNode;
}

/** Keep the measured space when a page leaves the window, releasing rows and detail reads. */
function PageWindow({
  offset,
  end,
  children,
}: {
  readonly offset: number;
  readonly end: number;
  readonly children: RenderPage;
}): React.JSX.Element {
  const watch = useContext(PageVisibility);
  const [nearby, setNearby] = useState(false);
  const [height, setHeight] = useState<number>();
  const [focused, setFocused] = useState(false);
  const observe = useCallback(
    (element: HTMLDivElement | null) => {
      if (element && watch)
        return watch(element, (visible, bounds) => {
          if (!visible && bounds.height > 0) setHeight(bounds.height);
          setNearby(visible);
        });
    },
    [watch],
  );
  const blockSize = height ?? `calc(${end - offset} * var(--meridian-plugin-row-height))`;
  return (
    <div
      className="meridian-plugins__page"
      ref={observe}
      onFocusCapture={() => setFocused(true)}
      onBlurCapture={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget)) setFocused(false);
      }}
    >
      {nearby || focused ? (
        children(offset, blockSize, end)
      ) : (
        <div aria-hidden="true" style={{ blockSize }} />
      )}
    </div>
  );
}
