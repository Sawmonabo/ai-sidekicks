// The settings screen: the page list, the pane holding one page, and the search above the list.
//
// No entry is hidden because its wire is unavailable (the list is the closed set of pages),
// nothing here awaits a page read, and the open page lives in the route, so a link and a press
// on the list are the same act and Back works. The pane resolves its page during render from the
// registry it is handed, which is built before the first render, so an effect would paint
// "missing" first. A window too narrow for both panes shows one at a time: the list alone on the
// address that names no page, and a page under `‹ Settings`. Before the background service first
// answers, the open page draws its heading and note over an empty body, since its body reads it.

import "./SettingsScreen.css";

import { useCallback, useId, useState } from "react";
import { useWindowStore } from "#renderer/store/window/hooks/useWindowStore.js";
import { useGoneSessionRaise } from "#renderer/store/window/hooks/useGoneSessionRaise.js";
import { MissingTargetLine } from "#renderer/components/MissingTargetLine/MissingTargetLine.js";
import { useMainProcessState } from "#renderer/store/window/hooks/useMainProcessState.js";
import { useOpenSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { settingsRoute, settingsSelection } from "#renderer/routing/readers.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { type SettingsPageRegistry } from "./pages/registry.js";
import { SETTINGS_PAGE_LABELS } from "./pages/labels.js";
import type { SettingsPageContext } from "./types.js";
import type { SettingsSearchHit } from "./search.js";
import { SETTINGS_PAGE_IDS, type SettingsPageId } from "#renderer/routing/settings-page-ids.js";
import { useCommitEditedFieldOnLeave } from "./hooks/useCommitEditedFieldOnLeave.js";
import { useFocusShownPane } from "./hooks/useFocusShownPane.js";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useLastSettingsPageId } from "./hooks/useLastSettingsPageId.js";
import { SettingsRouteContext } from "./hooks/useSettingsControlLanding.js";
import type { AppRoute } from "#renderer/routing/routes.js";
import { useSettingsPageIdleWarm } from "./hooks/useSettingsPageIdleWarm.js";
import { useSettingsPaneArrangement } from "./hooks/useSettingsPaneArrangement.js";
import { useSettingsSearch } from "./hooks/useSettingsSearch.js";
import { SettingsSearchField } from "./components/SettingsSearchField.js";
import { SettingsPageList } from "./components/SettingsPageList.js";
import { SettingsSearchResults } from "./components/SettingsSearchResults.js";
import { SettingsToolInventory } from "./components/SettingsToolInventory.js";
import { SettingsPane } from "./components/SettingsPane.js";

/** Props for {@link SettingsScreen}. */
export interface SettingsScreenProps {
  readonly context: ScreenContext;
  /**
   * The pages this screen may render.
   *
   * A prop, not a singleton: tests supply their own registry.
   */
  readonly pages: SettingsPageRegistry;
}

/** The settings screen: page list, search, and the pane for the open page. */
export function SettingsScreen(props: SettingsScreenProps): React.JSX.Element {
  const { context, pages } = props;
  const { route, frameStore } = context;
  const requestedPage = route.kind === "settings" ? route.page : undefined;
  // The route accessor is the one reader of the selection union.
  const selection = settingsSelection(route);
  // A second press on the same result is a new arrival, even at an unchanged address.
  const [searchRoute, setSearchRoute] = useState<AppRoute>();
  // State rather than refs, so what measures and watches these boxes starts once they mount.
  const [screen, setScreen] = useState<HTMLElement | null>(null);
  const [listPane, setListPane] = useState<HTMLDivElement | null>(null);
  const [pagePane, setPagePane] = useState<HTMLDivElement | null>(null);
  const hitsId = useId();
  // Subscribed, not read once: a getter read during render would not re-render when a session
  // opens in another destination.
  const retainedSessionId = useWindowStore(frameStore, (state) => state.lastOpenedSessionId);
  // A step back here off a gone session says so at the top of the body: no control here points
  // into a session.
  const goneSessionRaise = useGoneSessionRaise(frameStore);

  const openPage = useCallback(
    (pageId: SettingsPageId): void => {
      frameStore.navigate(settingsRoute(pageId, undefined));
    },
    [frameStore],
  );
  // A cursor move only follows the keys, so it takes the place of the page it left in the
  // window's history rather than adding one Back would have to walk through.
  const followCursorToPage = useCallback(
    (pageId: SettingsPageId): void => {
      frameStore.replaceRoute(settingsRoute(pageId, undefined));
    },
    [frameStore],
  );
  const openSearchHit = useCallback(
    (hit: SettingsSearchHit): void => {
      const destination = settingsRoute(hit.pageId, hit.controlId);
      setSearchRoute(destination);
      frameStore.navigate(destination);
    },
    [frameStore],
  );
  const showPageList = useCallback((): void => {
    frameStore.navigate({ kind: "settings", page: undefined });
  }, [frameStore]);

  const pageScrollbar = useDrawOverlayScrollbar<HTMLDivElement>();
  const search = useSettingsSearch(
    pages,
    context.bridge,
    context.hasServiceAnswered,
    openSearchHit,
  );
  const arrangement = useSettingsPaneArrangement({
    screen,
    pagePane,
    requestedPage,
  });
  useCommitEditedFieldOnLeave(frameStore, pagePane);
  const isOneAtATime = arrangement === "one-at-a-time";
  // The rail reopens the saved page by address. The bare address shows the first page beside
  // the list, or just the list when the two panes do not fit.
  const visiblePage = requestedPage ?? (isOneAtATime ? undefined : SETTINGS_PAGE_IDS[0]);
  const isShowingPage = visiblePage !== undefined;
  const currentPageId = pageIdFor(visiblePage);
  // Measuring the wide layout must not overwrite the last page before a narrow list opens.
  const restingPageId = useLastSettingsPageId(
    context.lastSettingsPage,
    requestedPage === undefined ? undefined : currentPageId,
  );
  useFocusShownPane({
    listPane,
    pagePane,
    shownPane: isOneAtATime ? (isShowingPage ? "page" : "list") : "both",
  });

  // The retained session, never the route's projection: every settings address names no
  // session, so a session-scoped page handed the projection would always render its
  // no-session arm. It is resolved here so a page cannot open a session during render;
  // `undefined` when this window has that session closed.
  const retainedSessionStore = useOpenSessionStore(context.sessionStoreRegistry, retainedSessionId);

  // One subscription per window; this reads it.
  const mainProcessState = useMainProcessState(frameStore);

  const pageContext: SettingsPageContext = {
    bridge: context.bridge,
    openPage,
    selection,
    retainedSessionId,
    retainedSessionStore,
    mainProcessState,
    appearance: context.appearance,
    updateReading: context.updateReading,
  };

  // Warm the deferred pages at idle: a person reads the list before choosing a page.
  useSettingsPageIdleWarm(pages);

  const hitIdAt = (hitIndex: number): string => `${hitsId}-${String(hitIndex)}`;

  return (
    <section
      ref={setScreen}
      className="meridian-settings"
      data-arrangement={arrangement}
      aria-label="Settings"
      onKeyDownCapture={(event) => {
        // A search press can move focus to an action before the person releases Enter.
        if (event.repeat && event.key === "Enter" && !event.nativeEvent.isComposing) {
          event.preventDefault();
          event.stopPropagation();
        }
      }}
    >
      <header className="meridian-settings__header">
        <h1>Settings</h1>
        {currentPageId && <span>{SETTINGS_PAGE_LABELS[currentPageId]}</span>}
        {goneSessionRaise === undefined ? null : (
          <div className="meridian-settings__gone-session">
            <MissingTargetLine
              target={goneSessionRaise.target}
              raisedKey={goneSessionRaise.raisedKey}
            />
          </div>
        )}
      </header>
      <div
        ref={setListPane}
        className="meridian-settings__list-pane"
        hidden={isOneAtATime && isShowingPage}
      >
        <SettingsSearchField
          label="Search settings"
          query={search.query}
          onQueryChange={search.setQuery}
          results={{
            onKeyDown: search.onFieldKeyDown,
            hitsId: search.isSearching && search.hits.length > 0 ? hitsId : undefined,
            highlightedHitId:
              search.isSearching && search.highlightedIndex !== undefined
                ? hitIdAt(search.highlightedIndex)
                : undefined,
          }}
        />
        {search.isSearching ? (
          <SettingsSearchResults
            hitsId={hitsId}
            query={search.query}
            hits={search.hits}
            highlightedIndex={search.highlightedIndex}
            hitIdAt={hitIdAt}
            onOpenHit={openSearchHit}
          />
        ) : null}
        <SettingsPageList
          currentPageId={currentPageId}
          restingPageId={currentPageId ?? restingPageId}
          onOpenPage={openPage}
          onCursorMove={isOneAtATime ? undefined : followCursorToPage}
          isCollapsed={search.isSearching}
        />
      </div>
      <div ref={setPagePane} className="meridian-settings__pane" hidden={!isShowingPage}>
        <SettingsToolInventory
          visible={currentPageId === "mcp-servers" && context.hasServiceAnswered}
        >
          {isShowingPage ? (
            <div className="meridian-settings__page-scroll" ref={pageScrollbar} key={currentPageId}>
              <SettingsRouteContext.Provider value={route}>
                <SettingsPane
                  pageId={currentPageId}
                  attempted={visiblePage}
                  context={pageContext}
                  pages={pages}
                  isSearchHit={route === searchRoute}
                  isPageBodyDrawn={context.hasServiceAnswered}
                  onShowPageList={isOneAtATime ? showPageList : undefined}
                />
              </SettingsRouteContext.Provider>
            </div>
          ) : null}
        </SettingsToolInventory>
      </div>
    </section>
  );
}

/** The page a `#/settings/<page>` address names, or `undefined` for none of them. */
function pageIdFor(page: string | undefined): SettingsPageId | undefined {
  return SETTINGS_PAGE_IDS.find((pageId) => pageId === page);
}
