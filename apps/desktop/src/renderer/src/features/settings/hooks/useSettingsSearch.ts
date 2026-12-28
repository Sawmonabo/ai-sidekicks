// The search box above the page list: what is typed, what it finds, and which hit is lit.
//
// Focus stays in the box while the arrows move the highlight over the hits, and Enter opens the
// lit one. A new term lights its first hit again, so a highlight never names a row of the list
// the person typed past.

import { useCallback, useContext, useMemo, useState, useSyncExternalStore } from "react";

import { movedRowIndex, type WindowedRowMove } from "#renderer/hooks/useWindowedRovingIndex.js";
import { useFuzzyMatcher } from "#renderer/hooks/useFuzzyMatcher.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useMachineSettingsStore } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useProviderAccountRead } from "#renderer/services/provider-accounts/hooks/useProviderAccountRead.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import type { ScreenContext } from "#renderer/registries/screens/context.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { ProviderSectionsContext } from "#renderer/store/providers/hooks/useProviderSections.js";
import { updateControlFor } from "../pages/general/controls.js";
import { resetShortcutsControl } from "../pages/keyboard/controls.js";
import { useKeyboardRows } from "../pages/keyboard/hooks/useKeyboardRows.js";
import { deviceControlList } from "../pages/devices/controls.js";
import { projectControlList } from "../pages/projects/controls.js";
import { providerControlsFor } from "../pages/providers/targets.js";
import type { SettingsPageRegistry } from "../pages/registry.js";
import { findSettings, type SettingsSearchHit } from "../search.js";

/** The box's state and the handlers it is drawn with. */
export interface SettingsSearch {
  readonly query: string;
  /** Whether a term is in the box, so the hits stand in for the page list. */
  readonly isSearching: boolean;
  readonly hits: readonly SettingsSearchHit[];
  /** The lit hit's position in `hits`, or `undefined` while there are none. */
  readonly highlightedIndex: number | undefined;
  readonly setQuery: (query: string) => void;
  readonly onFieldKeyDown: (keyEvent: React.KeyboardEvent) => void;
}

/** Hold the search for one mount of the screen; `openHit` is what Enter on a hit does. */
export function useSettingsSearch(
  pages: SettingsPageRegistry,
  {
    bridge,
    hasServiceAnswered,
    updateReading,
  }: Pick<ScreenContext, "bridge" | "hasServiceAnswered" | "updateReading">,
  openHit: (hit: SettingsSearchHit) => void,
  webMachineName: string | undefined,
): SettingsSearch {
  const [query, changeQuery] = useState("");
  const [highlight, setHighlight] = useState<SettingsSearchHit>();
  const isSearching = query.trim() !== "";
  const matcher = useFuzzyMatcher(query, isSearching);
  const clock = useBridgeClock();
  const providers = useContext(ProviderSectionsContext)?.state;
  const enabled = isSearching && hasServiceAnswered;
  const update = enabled && updateReading ? updateControlFor(updateReading.reading) : undefined;
  const { changedRows } = useKeyboardRows(enabled && !!pages.descriptorFor("keyboard"));
  const reset = useMemo(() => resetShortcutsControl(changedRows.length), [changedRows.length]);
  const sections =
    enabled && providers?.status === "served" && pages.descriptorFor("providers")
      ? providers.sections
      : undefined;
  const { state } = useProviderAccountRead(bridge, clock, sections !== undefined);
  const accounts = state.kind === "loaded" ? state.value : state.lastRegistry;
  const settings = useMachineSettingsStore(bridge, sections !== undefined);
  const readPolicies = () =>
    sections && settings.value?.snapshot().reading?.settings.accountSwitching;
  const policies = useSyncExternalStore(settings.subscribe, readPolicies, readPolicies);
  const projects = useProjectList(
    projectListFeedFor(bridge),
    enabled && !!pages.descriptorFor("projects"),
  );
  const entries = useMemo(
    () =>
      pages.entries({
        general: update ? [update] : [],
        keyboard: reset ? [reset] : [],
        providers: sections ? providerControlsFor(sections, accounts, policies) : [],
        projects: projectControlList(projects, bridge.native.openInEditor !== undefined),
        devices: webMachineName === undefined ? [] : deviceControlList(bridge),
      }),
    [accounts, bridge, pages, policies, projects, sections, update, reset, webMachineName],
  );
  // The matcher can become ready after the list opens. Keep a moved highlight on the same
  // destination through rescoring and through late project or account arrivals.
  const hits = useMemo(() => findSettings(entries, query), [entries, query, matcher]);
  const highlightedIndex =
    hits.length === 0
      ? undefined
      : highlight === undefined
        ? 0
        : Math.max(
            0,
            hits.findIndex(
              (hit) => hit.pageId === highlight.pageId && hit.controlId === highlight.controlId,
            ),
          );
  const setQuery = useCallback((next: string) => {
    changeQuery(next);
    setHighlight(undefined);
  }, []);
  const onFieldKeyDown = useCallback(
    (keyEvent: React.KeyboardEvent): void => {
      if (
        keyEvent.defaultPrevented ||
        keyEvent.nativeEvent.isComposing ||
        keyEvent.altKey ||
        keyEvent.metaKey ||
        keyEvent.ctrlKey ||
        keyEvent.shiftKey ||
        highlightedIndex === undefined
      ) {
        return;
      }
      if (keyEvent.key === "Enter") {
        const hit = hits[highlightedIndex];
        if (hit !== undefined) {
          keyEvent.preventDefault();
          openHit(hit);
        }
        return;
      }
      const move = HIGHLIGHT_MOVE_BY_KEY[keyEvent.key];
      if (move === undefined) {
        return;
      }
      keyEvent.preventDefault();
      setHighlight(hits[movedRowIndex(move, highlightedIndex, hits.length, false)]);
    },
    [highlightedIndex, hits, openHit],
  );

  return {
    query,
    isSearching,
    hits,
    highlightedIndex,
    setQuery,
    onFieldKeyDown,
  };
}

/**
 * The keys that move the highlight. Home and End are left to the text field, where they move the
 * caret.
 */
const HIGHLIGHT_MOVE_BY_KEY: Readonly<Record<string, WindowedRowMove>> = {
  ArrowDown: "next",
  ArrowUp: "previous",
};
