// The pane layout acts against a real layout: what each moves and what each says. Where DOM focus
// lands is the view's (`SessionPaneLayout.test.tsx`); here the view's focus follows at once.

import { describe, expect, it, vi } from "vitest";

import type { Announce } from "#renderer/components/LiveAnnouncer/announcer.js";
import { PaneLayoutStore } from "./store.js";
import { paneLayoutActsOn, type PaneLayoutActs } from "./acts.js";
import { type DaemonReply } from "#renderer/services/daemon/reply.js";
import { type InspectedCheckout } from "#renderer/services/daemon/session/workspace.js";

const WORKTREE = { kind: "worktree", id: "worktree-01" } as const;

/** Review and Sidekicks along the row, in that order, and the terminal below it. */
function reviewSidekicksTerminal(): PaneLayoutStore {
  const layout = new PaneLayoutStore();
  layout.open({ kind: "diff", entity: WORKTREE });
  layout.open({ kind: "agents" });
  layout.open({ kind: "terminal" });
  return layout;
}

function announcer(): Announce & { readonly said: string[][] } {
  const said: string[][] = [];
  const announce = vi.fn<Announce>((message: string, politeness?: string) => {
    said.push([message, politeness ?? "polite"]);
  });
  return Object.assign(announce as unknown as Announce, { said });
}

/**
 * The acts on `layout`, with DOM focus standing in as the layout following the focus that lands,
 * and the session bound to `checkout`.
 */
function actsOn(
  layout: PaneLayoutStore,
  announce: Announce,
  checkout: DaemonReply<InspectedCheckout | undefined> = { status: "served", value: undefined },
): PaneLayoutActs {
  return paneLayoutActsOn(layout, announce, {
    focusPane: (paneId) => {
      layout.focus(paneId);
    },
    readInspectedCheckout: () => Promise.resolve(checkout),
  });
}

function focusKind(layout: PaneLayoutStore, kind: string): void {
  layout.focus(layout.snapshot().panes.find((pane) => pane.kind === kind)?.paneId ?? "");
}

describe("opening the inspector", () => {
  it("opens it on the session's workspace beside the focused pane, which takes focus back on close", async () => {
    const layout = reviewSidekicksTerminal();
    const announce = announcer();
    focusKind(layout, "diff");
    const review = layout.snapshot().focusedPaneId;
    const workspace = { kind: "workspace", id: "workspace-01" } as const;

    actsOn(layout, announce, { status: "served", value: workspace }).openInspector();
    await vi.waitFor(() => {
      expect(layout.snapshot().panes.map((pane) => pane.kind)).toStrictEqual([
        "diff",
        "inspector",
        "agents",
        "terminal",
      ]);
    });
    const inspector = layout.snapshot().panes[1];
    expect(inspector?.entity).toStrictEqual(workspace);
    expect(layout.snapshot().focusedPaneId).toBe(inspector?.paneId);
    layout.close(inspector?.paneId ?? "");
    expect(layout.snapshot().focusedPaneId).toBe(review);
    expect(announce.said).toStrictEqual([]);
  });
});
