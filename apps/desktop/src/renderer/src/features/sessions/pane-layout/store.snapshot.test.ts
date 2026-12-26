// What a saved pane layout carries and the ways a saved one can be wrong. An unknown version,
// unknown kind, unminted id, invalid entity, side or terminal place is dropped and reported as a
// value a view can render. Decoding also drops a second pane of one kind.

import { describe, expect, it } from "vitest";

import { PaneLayoutStore } from "./store.js";
import { PANE_LAYOUT_SNAPSHOT_HEADER_KEY } from "./snapshot.js";

const WORKTREE = { kind: "worktree", id: "worktree-01" } as const;

/** Review, Preview, the inspector and the terminal, moved off every default a record can hold. */
function arrangedLayout(): PaneLayoutStore {
  const layout = new PaneLayoutStore();
  const review = layout.open({ kind: "diff", entity: WORKTREE });
  layout.open({ kind: "browser" }, { linkedSourcePaneId: review });
  const inspector = layout.open({ kind: "inspector", entity: WORKTREE });
  layout.open({ kind: "terminal" });
  layout.reorderPane(inspector, 0);
  // Past the conversation-facing end, so the block stands left of the conversation.
  layout.movePane(inspector, -1);
  layout.placeTerminal("above");
  layout.focus(review);
  return layout;
}

describe("what a restore refuses", () => {
  it("drops each pane it cannot believe and keeps the rest", () => {
    const snapshot = arrangedLayout().toSnapshot();
    snapshot["pane-91"] = { position: 5, kind: "holodeck" };
    // The transcript is the conversation's, never a pane in the block.
    snapshot["pane-92"] = { position: 6, kind: "transcript" };
    // Half an entity is not guessed at.
    snapshot["pane-93"] = { position: 7, kind: "agents", entityId: "agent-02" };
    // A second Review: one pane per kind, the first in position order kept.
    snapshot["pane-94"] = {
      position: 8,
      kind: "diff",
      entityKind: "worktree",
      entityId: "worktree-02",
    };
    // An id this build never mints, which the view would put in a selector.
    snapshot["pane-0"] = { position: 9, kind: "agents" };
    const header = snapshot[PANE_LAYOUT_SNAPSHOT_HEADER_KEY];
    if (header === undefined) {
      throw new Error("the snapshot carried no header");
    }
    header["side"] = "up";
    header["terminalPlace"] = "beside";

    const restored = new PaneLayoutStore();
    const report = restored.restore(snapshot, { side: false, terminalPlace: false });
    for (const pane of restored.pendingPanes) restored.confirmSubject(pane, true);

    expect(restored.snapshot().panes.length).toBe(4);
    expect(restored.snapshot().panes.map((pane) => pane.paneId)).not.toContain("pane-94");
    expect(restored.snapshot().panes.map((pane) => pane.kind)).not.toContain("agents");
    expect(restored.snapshot().side).toBe("right");
    expect(restored.snapshot().terminalPlace).toBe("below");
    expect(report.refusals.map((refusal) => refusal.code)).toStrictEqual([
      "pane-id-invalid",
      "pane-kind-unknown",
      "pane-kind-unknown",
      "pane-entity-invalid",
      "pane-kind-duplicate",
      "side-unknown",
      "terminal-place-unknown",
    ]);
  });
});
