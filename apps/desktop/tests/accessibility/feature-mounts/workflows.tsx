// Mount the workflow run's screen through its registered body and deliver its fixture reads.

import type { FunctionComponent } from "react";

import { expect, onTestFinished } from "vitest";

import { renderSettled } from "../../helpers/app/harness.js";
import { advanceScenarioUntil } from "../../helpers/scenario/manual-clock.js";
import { createFixtureBridge } from "#renderer/services/platform/bridge.fixture.js";
import { type PlatformBridge } from "#renderer/services/platform/bridge.js";
import { FixtureBridgeProvider } from "../../helpers/app/frame-fixtures.js";
import { CONCURRENT_STREAMING_SCENARIO } from "#fixtures/scenarios/concurrent-streaming.js";
import { type AppRoute } from "#renderer/routing/routes.js";
import { type ScreenContext } from "#renderer/registries/screens/context.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { MAXIMUM_LIVE_DRAFT_COUNT } from "#renderer/store/persistence/caps.js";
import { DraftStore } from "#renderer/store/drafts.js";
import { UiStateStore } from "#renderer/store/persistence/ui-state-store.js";
import { WindowStore } from "#renderer/store/window/store.js";
import { SessionStoreRegistry } from "#renderer/store/session/registry.js";
import {
  openingPageLimit,
  offScreenRowLimit,
  readsNothing,
} from "../../helpers/session/store/fixtures.js";
import {
  createWorkflowCommandTargets,
  registerWorkflowPanes,
  registerWorkflowScreens,
} from "#renderer/features/workflows/index.js";
import { PaneRegistry } from "#renderer/registries/panes/registry.js";
import { LastSettingsPage } from "#renderer/store/last-settings-page.js";
import { UPDATE_NOT_READ } from "#test/helpers/update-reading.js";
import { resolvedScreenBody } from "./pane-body-resolution.js";
import { COMPOSED_ENTITY_PROJECTORS } from "./projector-composition.js";
import { type MountedView } from "./queries.js";

/** A registry carrying exactly this feature's pane claims, built per call so no state is shared. */
function workflowPaneRegistry(): PaneRegistry {
  const registry = new PaneRegistry();
  registerWorkflowPanes(registry);
  return registry;
}

/** The UI-state store over the page's database a mount hands its view, closed at test end. */
function openUiStateStore(): UiStateStore {
  const store = UiStateStore.opening();
  onTestFinished(async () => store.close());
  return store;
}

/**
 * The screen body the rail holds for the workflows screen, as a component, or a throw.
 *
 * It throws, not returns undefined, so a feature that stopped claiming its screen fails here by
 * name instead of the audit passing over an empty box.
 */
async function screenBodyComponent(): Promise<FunctionComponent<{ context: ScreenContext }>> {
  const render = await resolvedScreenBody("workflows", (registry) => {
    registerWorkflowScreens(registry, createWorkflowCommandTargets());
  });
  return ({ context }) => render(context);
}

/**
 * The screen context the rail mounts the workflows screen with at `route`. The session-store
 * registry is real and empty because this window has opened nothing.
 */
function screenContext(bridge: PlatformBridge, route: AppRoute): ScreenContext {
  const uiStateStore = openUiStateStore();
  return {
    route,
    bridge,
    frameStore: new WindowStore({ initialRoute: route }),
    sessionStore: undefined,
    // The registry hands its fold to every store it opens, so it takes the window's composition.
    sessionStoreRegistry: new SessionStoreRegistry({
      read: readsNothing,
      openingPageLimit,
      offScreenRowLimit,
      projectors: COMPOSED_ENTITY_PROJECTORS,
    }),
    hasServiceAnswered: true,
    paneRegistry: workflowPaneRegistry(),
    uiStateStore,
    draftStore: new DraftStore({ maximumDraftCount: MAXIMUM_LIVE_DRAFT_COUNT }),
    lastSettingsPage: new LastSettingsPage(uiStateStore),
    chooseScheme: () => undefined,
    updateReading: UPDATE_NOT_READ,
  };
}

/** Mount a workflow run and deliver its reads through the named visible form controls. */
export async function mountWorkflowRunPage(
  workflowRunId: string,
  drawnWords: readonly string[],
): Promise<MountedView> {
  const route: AppRoute = { kind: "workflows", tab: "runs", runId: workflowRunId };
  const fixture = createFixtureBridge({ scenario: CONCURRENT_STREAMING_SCENARIO });
  const { bridge } = fixture;
  const WorkflowsScreenBody = await screenBodyComponent();
  const { container } = await renderSettled(
    <FixtureBridgeProvider fixture={fixture}>
      <LiveAnnouncerProvider>
        <WorkflowsScreenBody context={screenContext(bridge, route)} />
      </LiveAnnouncerProvider>
    </FixtureBridgeProvider>,
  );
  await advanceScenarioUntil(fixture.scenarioEngine, () => {
    for (const words of drawnWords) {
      expect(container.textContent).toContain(words);
    }
  });
  const element = container.querySelector<HTMLElement>(".meridian-workflows-destination");
  if (element === null) {
    throw new Error("the workflows screen rendered no root");
  }
  return { element, bridge };
}
