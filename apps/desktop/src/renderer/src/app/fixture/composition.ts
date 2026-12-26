// The fixture launch's composition: which scenario a window plays, and the handles a test
// driver reads off the page. The main process has already checked the launch against the
// catalog, so a scenario or session named here exists.

import { paneRegistry } from "#renderer/registries/panes/registry.js";
import { screenRegistry } from "#renderer/registries/screens/registry.js";
import { windowTripwires } from "#renderer/lib/tripwires/registry.js";
import { formatRoute } from "#renderer/routing/routes.js";
import { ScenarioFixtureControl } from "#renderer/services/daemon/selection.fixture.js";
import type { BridgeComposition } from "#renderer/services/platform/bridge-context.js";
import { readFixtureLaunch, readInstalledBridge } from "#renderer/services/platform/live-bridge.js";
import { createFixtureBridge } from "#renderer/services/platform/bridge.fixture.js";
import type { FixtureLaunch } from "#shared/fixture-launch.js";
import { findScenario } from "#fixtures/index.js";
import {
  SCENARIO_FIXTURE_GLOBAL,
  SESSION_DIAGNOSTICS_FIXTURE_GLOBAL,
  TRIPWIRE_FIXTURE_GLOBAL,
} from "./global-names.js";
import { registerPaneHarnessScreen } from "../pane-harness/register-screen.js";

/**
 * The composition this window's launch asks for, or `undefined` for a normal launch.
 *
 * A launch that names a session opens it by writing the address before the first render. A
 * fixture launch also registers the pane harness, the screen the endurance tier mounts a
 * registered pane body through.
 */
export function composeFixtureLaunch(): BridgeComposition | undefined {
  const launch = readFixtureLaunch();
  if (launch === undefined) {
    return undefined;
  }
  if (launch.sessionId !== undefined) {
    history.replaceState(null, "", formatRoute({ kind: "session", sessionId: launch.sessionId }));
  }
  registerPaneHarnessScreen(screenRegistry, paneRegistry);
  return createFixtureComposition(launch);
}

/**
 * A composition playing one scenario from the catalog.
 *
 * Each bridge runs on its scenario engine's frozen clock; the engine is what the provider
 * disposes and the page's scenario control drives.
 *
 * A removal deletes its page property only while it still holds what this install wrote:
 * several consoles mount into one document in the browser tiers, and an earlier window's
 * teardown must not strip a later window's handle.
 */
export function createFixtureComposition(selection: string | FixtureLaunch): BridgeComposition {
  const scenario =
    typeof selection === "string"
      ? findScenario(selection)
      : findScenario(selection.scenarioId, selection.endurance);
  const page = globalThis as unknown as Record<string, unknown>;
  return {
    createBridge: () => {
      const installed = readInstalledBridge();
      const { bridge, scenarioEngine } = createFixtureBridge({
        scenario,
        ...(installed && {
          applicationMenu: {
            subscribeToWindowAction: installed.window.subscribeToWindowAction,
            markLayoutReady: installed.window.markLayoutReady,
            ...(installed.app.drawsWindowTitle && {
              showApplicationMenu: installed.window.showApplicationMenu,
            }),
          },
        }),
      });
      return {
        bridge,
        clock: scenarioEngine.clock,
        disposal: scenarioEngine,
        installHandles: () => {
          const removeTripwires = hangOnPage(page, TRIPWIRE_FIXTURE_GLOBAL, windowTripwires);
          const removeScenarioControl = hangOnPage(
            page,
            SCENARIO_FIXTURE_GLOBAL,
            new ScenarioFixtureControl(scenarioEngine),
          );
          // An interactive group streams without a test driver. Browser callers and the
          // endurance tier continue to choose their own exact frames.
          const stop =
            typeof selection !== "string" && scenario.history ? scenarioEngine.play() : undefined;
          return () => {
            stop?.();
            removeScenarioControl();
            removeTripwires();
          };
        },
      };
    },
    installSessionDiagnostics: (diagnostics) =>
      hangOnPage(page, SESSION_DIAGNOSTICS_FIXTURE_GLOBAL, diagnostics),
  };
}

function hangOnPage(page: Record<string, unknown>, name: string, value: unknown): () => void {
  page[name] = value;
  return () => {
    if (page[name] === value) {
      delete page[name];
    }
  };
}
