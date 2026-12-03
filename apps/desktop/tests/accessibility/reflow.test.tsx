// Check WCAG reflow for a busy sessions view and a settings form at the minimum width.
// Exercise unbroken wire text separately so fixture identifiers cannot hide overflow.

import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { renderAppSettled, renderSettled } from "../helpers/app/harness.js";
import { liveBridgeWrapper } from "../helpers/app/frame-fixtures.js";
import { describeHorizontalOverflow } from "../helpers/horizontal-overflow.js";
import { narrowTesterViewportTo, restoreTesterViewport } from "./reflow.js";
import { CONCURRENT_STREAMING_SCENARIO_ID } from "#fixtures/scenarios/concurrent-streaming.js";
import { installMeridianTokens } from "#renderer/app/token-installation.js";
import { formatRoute } from "#renderer/routing/routes.js";
import { SessionRow } from "#renderer/features/sessions/components/SessionRow.js";
// Imported for its side effect: the lazily-loaded settings chunk root imports the settings
// stylesheets the settings case measures.
import "#renderer/features/settings/screen-body.js";
import { REFLOW_MIN_WIDTH_PX } from "#renderer/styles/palette.js";

/**
 * A wire identifier with no break opportunity anywhere in it. A UUID's hyphens are break
 * opportunities, so whether one fits depends on the font; this id overflows in every font
 * unless the box wraps whatever the wire sent.
 */
const UNBREAKABLE_SESSION_ID = "b3a7c1d95e2f48a06b1c3d5e7f9012345678abcdef0123456789abcdef012345";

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

  it("wraps a session identifier that has no break opportunity in it", async () => {
    // The row writes its clock figures in the machine's clock, which the bridge carries.
    const BridgeHost = liveBridgeWrapper();
    const { container } = await renderSettled(
      <BridgeHost>
        <SessionRow
          row={{
            sessionId: UNBREAKABLE_SESSION_ID,
            name: undefined,
            firstMessagePreview: undefined,
            shape: undefined,
            state: "active",
            listedActivity: undefined,
            touchedAtIso: undefined,
            userIds: [],
          }}
          onOpen={() => undefined}
          age={undefined}
          activity={undefined}
        />
      </BridgeHost>,
    );

    // The harness sizes its container to the viewport, which `beforeEach` narrowed to the floor,
    // so the row is laid out in exactly the width 1.4.10 asks about.
    expect(container.getBoundingClientRect().width).toBe(REFLOW_MIN_WIDTH_PX);
    expect(describeHorizontalOverflow(container)).toStrictEqual([]);
  });
});
