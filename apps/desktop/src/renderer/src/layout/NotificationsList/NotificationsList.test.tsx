import { act, fireEvent, render, within } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { PlatformBridgeProvider } from "#renderer/services/platform/PlatformBridgeProvider.js";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import type { AttentionItem } from "@ai-sidekicks/contracts/attention";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { bridgeOnClock } from "#test/helpers/fixture/bridge.js";
import { ManualClock } from "#renderer/lib/clock.js";
import { refuse } from "#renderer/lib/refusal/contract.js";
import { settle } from "#test/helpers/settle.js";
import { NotificationsList } from "./NotificationsList.js";
import { useAttentionProjection } from "#renderer/store/attention/hooks/useAttentionProjection.js";
import { AttentionSummary, type AttentionFeed } from "#renderer/store/attention/summary.js";
import {
  providerBuildItem,
  RELEASE_NOTES_ADDRESS,
  UPDATED_PROVIDER_ID,
} from "#renderer/store/attention/provider-build.test-support.js";

/** The session the items here belong to. */
const SESSION_A = "019b7892-1a00-7c31-8110-cca0117a0a01" as SessionId;

function item(): AttentionItem {
  return {
    id: "attention-1",
    momentId: "moment-1",
    sessionId: SESSION_A,
    trigger: "pendingApproval",
    severity: "actionable",
    displayName: "Fix the login flow",
    stateWord: "Waiting on you",
    sourceEventId: "event-1",
    createdAt: "2026-01-01T10:00:00.000Z",
    bannerState: "pending",
    seen: false,
  };
}

describe("the live notification list", () => {
  function ReadThroughCenter(props: { readonly feed: AttentionFeed }): React.JSX.Element {
    return (
      <NotificationsList
        isForeground
        reading={useAttentionProjection(props.feed)}
        onClose={vi.fn()}
      />
    );
  }

  it("holds one feed across updates and opens it again on Try again", () => {
    const clock = new ManualClock(0);
    const readers: Parameters<AttentionFeed>[0][] = [];
    const release = vi.fn();
    const feed: AttentionFeed = (deliver) => {
      readers.push(deliver);
      return release;
    };
    const view = render(
      <PlatformBridgeProvider bridge={bridgeOnClock("attention", clock).bridge} clock={clock}>
        <LiveAnnouncerProvider clock={clock}>
          <ReadThroughCenter feed={feed} />
        </LiveAnnouncerProvider>
      </PlatformBridgeProvider>,
    );
    const list = view.getByRole("region", { name: "Notifications" });
    act(() => {
      readers[0]!({ items: [item()], isCurrent: () => true });
    });
    expect(list.textContent).toContain("Fix the login flow");
    act(() => {
      readers[0]!({ items: [], isCurrent: () => true });
    });
    expect(list.textContent).not.toContain("Fix the login flow");
    expect(readers).toHaveLength(1);
    act(() => {
      readers[0]!({
        refusal: refuse("attention", "read-failed", "Lost connection"),
        retryStanding: "spent",
      });
    });
    expect(list.textContent).toContain("Couldn't load notifications");
    fireEvent.click(view.getByRole("button", { name: "Try again" }));
    expect(release).toHaveBeenCalledOnce();
    act(() => {
      readers[1]!({ items: [item()], isCurrent: () => true });
    });
    expect(list.textContent).not.toContain("Couldn't load notifications");
    expect(list.textContent).toContain("Fix the login flow");
    view.unmount();
    expect(release).toHaveBeenCalledTimes(2);
  });
});

describe("a provider's new build in the list", () => {
  it("draws under Earlier, uncounted, and lands on its provider's section", async () => {
    const clock = new ManualClock(0);
    const { bridge } = bridgeOnClock("attention", clock);
    const openExternal = vi.fn<(url: string) => Promise<void>>(() => Promise.resolve());
    const onOpen = vi.fn();
    const bridgeOpeningLinks = { ...bridge, native: { ...bridge.native, openExternal } };
    const view = render(
      <PlatformBridgeProvider bridge={bridgeOpeningLinks} clock={clock}>
        <LiveAnnouncerProvider clock={clock}>
          <NotificationsList
            isForeground
            reading={{
              phase: "read",
              isCurrent: () => true,
              summary: new AttentionSummary([item(), providerBuildItem()]),
            }}
            onOpen={onOpen}
            onClose={vi.fn()}
          />
        </LiveAnnouncerProvider>
      </PlatformBridgeProvider>,
    );

    // The waiting group counts the approval alone; the build sits under Earlier.
    const waiting = view.getByRole("region", { name: "Waiting on you" });
    expect(waiting.textContent).toContain("Waiting on you 1");
    expect(within(waiting).queryByText("Claude Code")).toBeNull();
    const earlier = view.getByRole("region", { name: "Earlier" });
    expect(within(earlier).getByText("Claude Code")).toBeTruthy();
    expect(within(earlier).getByText("updated · 2.1.293 → 2.1.294")).toBeTruthy();

    fireEvent.click(within(earlier).getByRole("button", { name: /Claude Code/u }));
    expect(onOpen).toHaveBeenCalledWith({
      kind: "settings",
      page: "providers",
      selection: UPDATED_PROVIDER_ID,
    });

    fireEvent.click(within(earlier).getByRole("button", { name: "What's new" }));
    await settle();
    expect(openExternal).toHaveBeenCalledWith(RELEASE_NOTES_ADDRESS);
  });
});
