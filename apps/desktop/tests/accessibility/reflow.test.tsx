// Check WCAG reflow for a busy sessions view and a settings form at the minimum width.
// Exercise unbroken wire text separately so short fixture names cannot hide overflow.

import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { renderAppSettled, renderSettled } from "../helpers/app/harness.js";
import { bridgeWrapper } from "../helpers/app/frame-fixtures.js";
import { createFixture } from "../helpers/fixture/bridge.js";
import { describeHorizontalOverflow } from "../helpers/horizontal-overflow.js";
import {
  offScreenRowLimit,
  openingPageLimit,
  readsNothing,
} from "../helpers/session/store/fixtures.js";
import { narrowTesterViewportTo, restoreTesterViewport } from "./reflow.js";
import { CONCURRENT_STREAMING_SCENARIO_ID } from "#fixtures/scenarios/concurrent-streaming.js";
import { installMeridianTokens } from "#renderer/app/token-installation.js";
import { formatRoute } from "#renderer/routing/routes.js";
import { FIX_LOGIN_SESSION_ID } from "#fixtures/data/session-list.js";
import { sessionListEntry } from "#renderer/store/session/directory/state.test-support.js";
import { SessionRow } from "#renderer/features/sessions/components/SessionRow.js";
import { SessionActionsContext } from "#renderer/features/sessions/hooks/useSessionActions.js";
import { WindowedListRow } from "#renderer/components/WindowedListRow/WindowedListRow.js";
import { SessionStoreRegistry } from "#renderer/store/session/registry.js";
import { WindowStore } from "#renderer/store/window/store.js";
// Imported for its side effect: the lazily-loaded settings chunk root imports the settings
// stylesheets the settings case measures.
import "#renderer/features/settings/screen-body.js";
import { REFLOW_MIN_WIDTH_PX } from "#renderer/styles/palette.js";

// A long unbroken title must stay inside the list even when the window is narrow.
const UNBREAKABLE_SESSION_NAME = "b3a7c1d95e2f48a06b1c3d5e7f9012345678abcdef0123456789abcdef012345";

beforeEach(() => {
  document.location.hash = "";
  installMeridianTokens(document);
  narrowTesterViewportTo(REFLOW_MIN_WIDTH_PX);
});

afterEach(() => {
  restoreTesterViewport();
});

describe("reflow — the console at 320 CSS px", () => {
  it.each([{ kind: "sessions" }, { kind: "settings", page: "providers" }] as const)(
    "needs no horizontal scroll on $kind",
    async (route) => {
      document.location.hash = formatRoute(route);
      const appWindow = await renderAppSettled(CONCURRENT_STREAMING_SCENARIO_ID);

      expect(appWindow.innerWidth).toBe(REFLOW_MIN_WIDTH_PX);
      expect(describeHorizontalOverflow(appWindow.document.documentElement)).toStrictEqual([]);
    },
  );

  it("keeps an unbroken session name inside the list", async () => {
    // The row writes its clock figures in the machine's clock, which the bridge carries.
    const { bridge } = createFixture();
    const BridgeHost = bridgeWrapper(bridge);
    const { container } = await renderSettled(
      <BridgeHost>
        <SessionActionsContext
          value={{
            bridge,
            frameStore: new WindowStore(),
            sessionStoreRegistry: new SessionStoreRegistry({
              openingPageLimit,
              offScreenRowLimit,
              read: readsNothing,
            }),
            edit: undefined,
            dragging: { current: undefined },
            setEdit: () => undefined,
            isDirectoryCurrent: () => true,
            isServiceUnreachable: false,
            canApplyEdit: () => false,
            perform: () => false,
          }}
        >
          <WindowedListRow as="div" rowIndex={0} totalRowCount={1} isTabbable>
            {(target) => (
              <SessionRow
                {...target}
                row={sessionListEntry({
                  sessionId: FIX_LOGIN_SESSION_ID,
                  name: UNBREAKABLE_SESSION_NAME,
                })}
                onOpen={() => undefined}
                cancelOpen={() => undefined}
                isCurrent={false}
                hasMenu
                hasUnseenCompletion={false}
                age="1m"
                activity="idle"
              />
            )}
          </WindowedListRow>
        </SessionActionsContext>
      </BridgeHost>,
    );

    // The harness sizes its container to the viewport, which `beforeEach` narrowed to the floor,
    // so the row is laid out in exactly the width 1.4.10 asks about.
    expect(container.textContent).toContain(UNBREAKABLE_SESSION_NAME);
    expect(container.getBoundingClientRect().width).toBe(REFLOW_MIN_WIDTH_PX);
    expect(describeHorizontalOverflow(container)).toStrictEqual([]);
  });
});
