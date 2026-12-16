// A failed pane chunk can be retried without carrying the earlier rejection forward.

import { fireEvent, render, within } from "@testing-library/react";
import { createElement } from "react";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import { settle } from "#test/helpers/settle.js";
import { drawnText } from "#test/helpers/live-region.js";
import { bridgeOnClock } from "#test/helpers/fixture/bridge.js";
import { paneContext } from "#test/helpers/pane-context.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { windowTripwires } from "#renderer/lib/tripwires/registry.js";
import { ErrorBoundary } from "#renderer/components/ErrorBoundary/ErrorBoundary.js";
import { RealClock } from "#renderer/lib/clock.js";
import { type LazyBodyModule } from "#renderer/components/LazyBody/loader.js";
import { type PaneContext } from "./context.js";
import { PaneRegistry } from "./registry.js";

/** The context a loader-form case mounts the diff pane with: over one workspace, no session. */
function diffPaneContext(): PaneContext {
  return paneContext(
    { kind: "diff", entity: { kind: "workspace", id: "workspace-pane-registry" } },
    { bridge: bridgeOnClock("pane-registry").bridge, sessionStore: undefined },
  );
}

const CHUNK_FETCH_FAILURE = "the diff chunk could not be fetched";

/**
 * A loader that fails its first `failureCount` calls, then lands the body; the call count is the
 * instrument.
 */
function loaderFailingBefore(
  failureCount: number,
  Body: (context: PaneContext) => React.ReactNode,
): {
  readonly load: () => Promise<LazyBodyModule<PaneContext>>;
  readonly callCount: () => number;
} {
  let callCount = 0;
  return {
    load: () => {
      callCount += 1;
      return callCount <= failureCount
        ? Promise.reject(new Error(CHUNK_FETCH_FAILURE))
        : Promise.resolve({ Body });
    },
    callCount: () => callCount,
  };
}

/** A body that says it is there, so a landed retry is visible. */
function diffBody(): React.ReactNode {
  return createElement("p", null, "the diff body");
}

/**
 * The router's mount shape, a component that resolves the descriptor as it renders, so a retry
 * does not remount a pre-built element.
 */
function MountedDiffPane(props: {
  readonly registry: PaneRegistry;
  readonly context: PaneContext;
}): React.ReactNode {
  return props.registry.descriptorFor("diff")?.render(props.context);
}

describe("a rejected body load — the error boundary's retry reaches it", () => {
  let restoreThrowOnReport = false;

  beforeEach(() => {
    // The tripwire registry throws on report in development, so the boundary's report from
    // `componentDidCatch` would become a second failure.
    restoreThrowOnReport = import.meta.env.DEV;
    windowTripwires.setThrowOnReport(false);
    windowTripwires.reset();
  });

  afterEach(() => {
    windowTripwires.setThrowOnReport(restoreThrowOnReport);
    windowTripwires.reset();
  });

  it("redraws once on its own and starts that allowance over on Try again", async () => {
    // A `LoaderBackedBody` lives as long as the window, so a kept rejected promise would answer
    // every later ask and "Try again" would remount onto the same dead promise.
    const registry = new PaneRegistry();
    const loader = loaderFailingBefore(3, diffBody);
    registry.register({ kind: "diff", owner: "repos", body: loader.load });

    const { container } = render(
      <ErrorBoundary regionName="review" clock={new RealClock()}>
        <MountedDiffPane registry={registry} context={diffPaneContext()} />
      </ErrorBoundary>,
      { wrapper: LiveAnnouncerProvider },
    );
    await settle();
    expect(loader.callCount()).toBe(2);
    expect(drawnText(container)).toContain("Couldn't load review");

    fireEvent.click(within(container).getByRole("button", { name: "Try again" }));
    await settle();

    expect(container.textContent).toContain("the diff body");
    expect(loader.callCount()).toBe(4);
  });
});
