// What the viewport draws and refuses to mount. `happy-dom` answers zero for every geometry read,
// so geometry-dependent states (the tail pill, the anchor holding across an append) are asserted in
// `reading-anchor.test.ts` and `features/transcript/viewport/controller.test.ts`. Here: the feed is
// named, only a slice of the log is in the document, a settled viewport has no timer armed, and
// mounting rows reads no selection.
// `withLaidOutViewport` stands in for the layout engine only; every module in the assertion path is
// the shipped one.

import { act, render, screen } from "@testing-library/react";
import { useEffect, useLayoutEffect } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { ManualClock, type Clock } from "#renderer/lib/clock.js";
import { TranscriptViewport } from "./TranscriptViewport.js";
import {
  useTranscriptViewport,
  type TranscriptViewportBinding,
} from "../hooks/useTranscriptViewport.js";
import type { ViewportRow } from "../snapshot.js";
import { CALM, syntheticRows, withLaidOutViewport } from "../controller.test-support.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";

const LONG_LOG_ROW_COUNT = 500;

interface BindingHolder {
  binding: TranscriptViewportBinding | undefined;
}

interface ComposedTranscriptViewportProps {
  readonly clock: Clock;
  readonly rows: readonly ViewportRow[];
  readonly renderRow: (row: ViewportRow) => React.ReactNode;
  readonly feedLabel: string;
  /** Filled on every commit, so a case can act on the binding the viewport got. */
  readonly holder?: BindingHolder;
  /** Called in each commit once the rows' layout effects have run. */
  readonly onCommit?: (binding: TranscriptViewportBinding) => void;
}

/**
 * The composition every viewport caller performs: mint one binding, hand it down. The viewport
 * does not mint its own, so rendering it bare would assert against an unrenderable component.
 */
function ComposedTranscriptViewport(props: ComposedTranscriptViewportProps): React.JSX.Element {
  const binding = useTranscriptViewport({
    clock: props.clock,
    rows: props.rows,
    ...CALM,
  });
  const { holder, onCommit } = props;
  useLayoutEffect(() => {
    onCommit?.(binding);
  });
  useEffect(() => {
    if (holder !== undefined) {
      holder.binding = binding;
    }
  });
  return (
    <TranscriptViewport
      binding={binding}
      renderRow={props.renderRow}
      feedLabel={props.feedLabel}
      firstReadSettled
      isShown
    />
  );
}

afterEach(() => {
  vi.restoreAllMocks();
});

function renderRow(row: ViewportRow): React.ReactNode {
  return <p>{row.key}</p>;
}

describe("the transcript viewport — the feed", () => {
  it("names the feed, and mounts far fewer rows than the log holds", () => {
    withLaidOutViewport({ content: "none" });
    const { container } = render(
      <ComposedTranscriptViewport
        clock={new ManualClock()}
        rows={syntheticRows(LONG_LOG_ROW_COUNT)}
        renderRow={renderRow}
        feedLabel="Transcript"
      />,
      { wrapper: LiveAnnouncerProvider },
    );
    expect(screen.getByRole("feed", { name: "Transcript" })).toBeDefined();
    const mounted = container.querySelectorAll(".meridian-transcript-viewport__row");
    expect(mounted.length).toBeGreaterThan(0);
    expect(mounted.length).toBeLessThan(LONG_LOG_ROW_COUNT / 4);
  });

  it("mounts its rows without reading the selection, behind one selection listener", () => {
    withLaidOutViewport({ content: "none" });
    // React puts its own `selectionchange` listener on the document with the first root it makes,
    // so one root goes up first and the count below is the transcript's alone.
    render(<p />);
    const addEventListener = vi.spyOn(document, "addEventListener");
    const getSelection = vi.spyOn(document, "getSelection");
    const { container } = render(
      <ComposedTranscriptViewport
        clock={new ManualClock()}
        rows={syntheticRows(LONG_LOG_ROW_COUNT)}
        renderRow={renderRow}
        feedLabel="Transcript"
      />,
      { wrapper: LiveAnnouncerProvider },
    );
    expect(container.querySelectorAll(".meridian-transcript-viewport__row").length).toBeGreaterThan(
      1,
    );
    expect(getSelection).not.toHaveBeenCalled();
    const selectionListeners = addEventListener.mock.calls.filter(
      ([type]) => type === "selectionchange",
    );
    expect(selectionListeners).toHaveLength(1);
  });

  it("arms no timer once the first paint has settled", () => {
    withLaidOutViewport({ content: "none" });
    const clock = new ManualClock();
    render(
      <ComposedTranscriptViewport
        clock={clock}
        rows={syntheticRows(20)}
        renderRow={renderRow}
        feedLabel="Transcript"
      />,
      { wrapper: LiveAnnouncerProvider },
    );
    // Row measurements coalesce onto one frame and the drawn band widens over the tasks after it;
    // after that a quiet viewport holds nothing armed.
    for (let pass = 0; pass < 4; pass += 1) {
      clock.runFrame();
      act(() => {
        clock.advance(0);
      });
    }
    expect(clock.pendingCount).toBe(0);
  });
});
