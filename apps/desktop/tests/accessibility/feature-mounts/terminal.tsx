// The terminal pane mounted for the accessibility tier, with its store fed the terminal-lease
// scenario's beats so the lease reading is the fixture's.

import { letFramesPass } from "#test/helpers/animation-frame.js";
import type { FunctionComponent } from "react";

import { registerTerminalPane } from "#renderer/features/terminal/contributions/panes.js";
import { type PaneContext } from "#renderer/registries/panes/context.js";
import { type ProjectedSessionEvent } from "#renderer/store/session/entities/vocabulary.js";
import { SessionStore } from "#renderer/store/session/store.js";
import { createFixtureBridge } from "#renderer/services/platform/bridge.fixture.js";
import { TERMINAL_LEASE_SCENARIO } from "#fixtures/scenarios/terminal-lease.js";
import { renderSettled } from "../../helpers/app/harness.js";
import { FixtureBridgeProvider } from "../../helpers/app/frame-fixtures.js";
import { settleEmulatorLoad } from "#renderer/features/terminal/emulator/components/XtermMountPoint.test-support.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { type MountedView, requireLabeledRegion } from "./queries.js";
import { paneContext } from "../../helpers/pane-context.js";
import { resolvedPaneBody } from "./pane-body-resolution.js";
import { COMPOSED_ENTITY_PROJECTORS } from "./projector-composition.js";

/**
 * A store holding every beat of the terminal-lease scenario, with the fold a window composes;
 * without projectors the scenario's `run.*` beats fold into no entity.
 */
function terminalSessionStore(): SessionStore {
  const store = new SessionStore({
    sessionId: TERMINAL_LEASE_SCENARIO.sessionId,
    projectors: COMPOSED_ENTITY_PROJECTORS,
  });
  // A read at the start of the log, so the store admits every beat from the first.
  store.initialize({ shape: "project", entities: [] });
  store.applyBatch(
    TERMINAL_LEASE_SCENARIO.beats.map((beat) => beat.event as ProjectedSessionEvent),
  );
  return store;
}

/**
 * The terminal pane, mounted and waited on until the emulator's chunk has landed and its renderer
 * has settled. The emulator loads through `import()`, so an early read would see the not-loaded
 * absence, not the grid; the renderer reports its mode once it attaches, a state change of its own.
 */
export async function mountTerminalPane(): Promise<MountedView> {
  const fixture = createFixtureBridge({ scenario: TERMINAL_LEASE_SCENARIO });
  const { bridge } = fixture;
  const TerminalPaneBody: FunctionComponent<PaneContext> = await resolvedPaneBody(
    "terminal",
    registerTerminalPane,
  );
  const { container } = await renderSettled(
    <FixtureBridgeProvider fixture={fixture}>
      <LiveAnnouncerProvider clock={fixture.scenarioEngine.clock}>
        <TerminalPaneBody
          {...paneContext(
            { kind: "terminal" },
            { paneId: "pane-terminal", bridge, sessionStore: terminalSessionStore() },
          )}
        />
      </LiveAnnouncerProvider>
    </FixtureBridgeProvider>,
  );
  await settleEmulatorLoad();
  // Let the first resize reading reach the rendered view before measuring it.
  await letFramesPass(2);
  const region = requireLabeledRegion(container, "Terminal");
  if (region.querySelector(".meridian-terminal-mount-point__mount-element textarea") === null) {
    throw new Error("the terminal emulator has not mounted its input");
  }
  return { element: region, bridge };
}
