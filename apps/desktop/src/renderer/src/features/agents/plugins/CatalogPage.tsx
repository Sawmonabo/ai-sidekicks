import { useCallback, useContext, useState, type ReactNode } from "react";
import type { PluginCatalogListResponse } from "@ai-sidekicks/contracts/plugin";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { ListedPlugin } from "./catalog.js";
import { PluginRefusal } from "./components/PluginRefusal.js";
import { useCatalogPage } from "./hooks/useCatalogPage.js";
import { PageVisibility } from "./hooks/usePluginDetails.js";
import { type Listing, PLUGINS_PER_PAGE } from "./services/catalog.js";

/** Reserve a scroll range for both marketplace and installed-only pages without mounting their rows. */
export function PluginPages({
  count,
  questions,
  children,
}: {
  readonly count: number;
  readonly questions: readonly { readonly position: number }[];
  readonly children: RenderPage;
}): React.JSX.Element {
  return (
    <>
      {Array.from({ length: Math.ceil(count / PLUGINS_PER_PAGE) }, (_, index) => {
        const offset = index * PLUGINS_PER_PAGE;
        return (
          <PageWindow
            key={offset}
            held={questions.some(
              ({ position }) => position >= offset && position < offset + PLUGINS_PER_PAGE,
            )}
            offset={offset}
            end={Math.min(count, offset + PLUGINS_PER_PAGE)}
          >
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
  provider,
  first,
  search,
  offset,
  listing,
  renderRow,
}: PageProps): React.JSX.Element {
  const clock = useClock();
  const {
    reply,
    retry,
    page: loaded,
  } = useCatalogPage(provider, search, offset, offset ? listing : undefined);
  const failure =
    reply?.status === "refused" ? (
      <PluginRefusal refusal={reply.refusal} retry={retry} />
    ) : undefined;
  const page = offset === 0 ? first : loaded;
  if (!page) {
    if (failure) return failure;
    return (
      <div style={{ blockSize }}>
        <LoadingNotice clock={clock} title="Loading plugins…" />
      </div>
    );
  }
  const workspaceStart = first.total - first.sharedWithMeTotal - first.workspaceTotal;
  const sharedStart = first.total - first.sharedWithMeTotal;
  return (
    <>
      {failure}
      <ul className="meridian-plugins__rows">
        {page.plugins.map((entry, index) => {
          const position = offset + index;
          const heading =
            entry.section === "workspace" && position === workspaceStart
              ? "Workspace"
              : entry.section === "sharedWithMe" && position === sharedStart
                ? "Shared with me"
                : undefined;
          const row = renderRow(entry, position, offset > 0 && reply?.status !== "served");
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
    </>
  );
}

type RenderPage = (offset: number, blockSize: string | number) => ReactNode;

interface PageProps {
  readonly blockSize: number | string;
  readonly provider: ProviderId;
  readonly first: PluginCatalogListResponse;
  readonly search: string;
  readonly offset: number;
  readonly listing: Listing;
  readonly renderRow: (plugin: ListedPlugin, position: number, stale: boolean) => ReactNode;
}

/** Keep the measured space when a page leaves the window, releasing rows and detail reads. */
function PageWindow({
  offset,
  end,
  held,
  children,
}: {
  readonly offset: number;
  readonly end: number;
  readonly held: boolean;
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
  const mounted = nearby || focused || held;
  const blockSize = height ?? `calc(${end - offset} * var(--meridian-plugin-row-height))`;
  return (
    <div
      className="meridian-plugins__page"
      ref={observe}
      role="group"
      aria-label={`Plugins ${offset + 1} to ${end}`}
      tabIndex={mounted ? -1 : 0}
      onFocusCapture={() => setFocused(true)}
      onBlurCapture={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget)) setFocused(false);
      }}
    >
      {mounted ? children(offset, blockSize) : <div aria-hidden="true" style={{ blockSize }} />}
    </div>
  );
}
