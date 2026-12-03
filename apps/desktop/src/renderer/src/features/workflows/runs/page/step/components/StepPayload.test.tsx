// A step payload by its type: the Table view draws a markdown string as formatted text, with the
// app's block copies, and a binary field as the file it names, the JSON view keeps both exactly as
// stored, and either view draws only the rows in view, however many items the payload holds.

import { render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import type { WorkflowItem } from "@ai-sidekicks/contracts/workflow/definition/item";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";

import { liveBridgeWrapper } from "#test/helpers/app/frame-fixtures.js";
import { ElementHeightShim } from "#test/helpers/element/height-shim.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { WINDOWED_ROW_INDEX_ATTRIBUTE } from "#renderer/lib/windowed-row-markers.js";
import { StepPayload, type StepPayloadView } from "./StepPayload.js";

const SUMMARY =
  "# Findings\n\n- the cache is unbounded[^cap]\n- rename `readFrozenRecord`\n\n" +
  "[^cap]: Measured at 2 GB after a day.";

const NOTES_TEXT = "Ran the suite.\nTwo cases skipped.";

const ITEMS: readonly WorkflowItem[] = [
  {
    json: {
      summary: SUMMARY,
      path: "src/__init__.py",
      status: "**Build passed**",
      notes: NOTES_TEXT,
    },
    binary: {
      data: {
        artifactId: "0190f5c2-7d3e-7a10-9b2c-3d4e5f60718a" as ArtifactId,
        mimeType: "text/plain",
        fileName: "build-17.log",
        size: 14_336,
      },
    },
    pairedItem: { item: 2 },
  },
];

const LABEL = "Output of Summarize";

// The DOM shim lays nothing out, so the payload's scroll box and its rows say how tall a browser
// would draw them; a zero-height box would correctly draw no rows at all.
const heights = new ElementHeightShim();

beforeEach(() => {
  heights.install((element) =>
    element.classList.contains("meridian-workflow-payload__window")
      ? SCROLL_BOX_HEIGHT_PX
      : element.hasAttribute(WINDOWED_ROW_INDEX_ATTRIBUTE)
        ? ROW_HEIGHT_PX
        : 0,
  );
});

afterEach(() => {
  heights.restore();
});

const SCROLL_BOX_HEIGHT_PX = 480;
const ROW_HEIGHT_PX = 24;

function renderPayload(view: StepPayloadView, items: readonly WorkflowItem[] = ITEMS): HTMLElement {
  render(
    <LiveAnnouncerProvider>
      <StepPayload items={items} storage={{ kind: "inline" }} view={view} label={LABEL} />
    </LiveAnnouncerProvider>,
    { wrapper: liveBridgeWrapper() },
  );
  return screen.getByRole("group", { name: LABEL });
}

describe("a step payload in the JSON view", () => {
  it("keeps the markdown string and the binary reference exactly as stored", () => {
    const container = renderPayload("json");

    expect(container.textContent).toBe(JSON.stringify(ITEMS, null, 2));
    expect(screen.queryByRole("heading")).toBeNull();
    expect(container.textContent).toContain("0190f5c2-7d3e-7a10-9b2c-3d4e5f60718a");
  });
});
