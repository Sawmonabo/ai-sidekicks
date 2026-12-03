// In Chromium a closing track stays mounted through its transition. It must be inert until
// removed, and reopening it during that transition must make the new content reachable.

import { act, cleanup, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it } from "vitest";

import { installMeridianTokens } from "#renderer/app/token-installation.js";
import { AppFrame } from "#renderer/layout/AppShell/AppFrame.js";
import { nextFrame } from "../helpers/animation-frame.js";
import { SESSIONS_ROUTE, frameProps, liveBridgeWrapper } from "../helpers/app/frame-fixtures.js";

/** The frame mounted with `sessionsTrack`, and a way to hand it another. */
interface MountedFrame {
  readonly frame: HTMLElement;
  readonly setSessionsTrack: (sessionsTrack: React.ReactNode | undefined) => void;
}

/**
 * Mounts the frame and lets it paint once, as a window does before anyone opens or closes its
 * track: a box with no style yet has nothing for a transition to start from.
 */
async function mountFrame(sessionsTrack: React.ReactNode | undefined): Promise<MountedFrame> {
  installMeridianTokens(document);
  const BridgeHost = liveBridgeWrapper();
  const frameWith = (track: React.ReactNode | undefined): React.JSX.Element => (
    <BridgeHost>
      <AppFrame
        {...frameProps(SESSIONS_ROUTE)}
        {...(track === undefined ? {} : { sessionsTrack: track })}
      >
        <p>the screen</p>
      </AppFrame>
    </BridgeHost>
  );
  const { container, rerender } = render(frameWith(sessionsTrack));
  const frame = container.querySelector<HTMLElement>(".meridian-frame");
  if (frame === null) {
    throw new Error("the frame rendered no grid");
  }
  // A frame callback runs before that frame's style pass, so the second one follows a paint.
  await nextFrame();
  await nextFrame();
  return {
    frame,
    setSessionsTrack: (track) => {
      act(() => {
        rerender(frameWith(track));
      });
    },
  };
}

/** The transitions the frame's own grid is running. */
function gridTransitions(frame: HTMLElement): Animation[] {
  return frame
    .getAnimations()
    .filter(
      (animation) =>
        animation instanceof CSSTransition &&
        animation.transitionProperty === "grid-template-columns",
    );
}

function sessionsTrackOf(frame: HTMLElement): HTMLElement | null {
  return frame.querySelector<HTMLElement>(".meridian-frame__sessions-track");
}

afterEach(cleanup);

describe("the sessions track", () => {
  it("keeps its content while it closes, inert, and drops it once the grid stops", async () => {
    const { frame, setSessionsTrack } = await mountFrame(<p>the sessions list</p>);

    setSessionsTrack(undefined);

    const closing = sessionsTrackOf(frame);
    expect(closing?.textContent).toBe("the sessions list");
    expect(closing?.inert).toBe(true);
    expect(gridTransitions(frame)).toHaveLength(1);

    // `waitFor` lets React flush the `transitionend` settle as it lands, inside its own act.
    await waitFor(() => {
      expect(sessionsTrackOf(frame)).toBeNull();
    });
    expect(gridTransitions(frame)).toStrictEqual([]);
  });

  it("stays open with its new content when it reopens before it has closed", async () => {
    const { frame, setSessionsTrack } = await mountFrame(<p>the sessions list</p>);

    setSessionsTrack(undefined);
    setSessionsTrack(<p>the sessions list, again</p>);

    // Opening again at once with the new content, not closing first and opening after.
    expect(sessionsTrackOf(frame)?.inert).toBe(false);
    expect(sessionsTrackOf(frame)?.textContent).toBe("the sessions list, again");
    await waitFor(() => {
      expect(gridTransitions(frame)).toStrictEqual([]);
    });
    const track = sessionsTrackOf(frame);
    expect(track?.textContent).toBe("the sessions list, again");
    expect(track?.inert).toBe(false);
  });
});
