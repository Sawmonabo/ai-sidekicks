// The pane layout acts a person can perform without a pointer, and what each announces.
//
// The layout's own key handler (`SessionPaneLayout.tsx`), the window's chords and the palette
// (through `mounted.ts`) dispatch the same acts.
//
// Focusing a pane moves DOM focus into it, and the layout follows the focus that lands; each act
// also says its result in a live region. The move acts say what the pointer's drop says
// (`move-announcement.ts`). A missing layout stays quiet. A checkout read that fails gets
// the Inspector pane's own refusal line and announcement.

import { TITLE_BY_PANE_KIND } from "#renderer/components/PaneFrame/PaneFrame.js";
import { isElement } from "@floating-ui/utils/dom";
import { isEditableTarget, isPlainEscape } from "#renderer/lib/editable-target.js";
import type { BlockPaneKind } from "#renderer/routing/panes/kinds.js";
import { OPEN_INSPECTOR_COMMAND } from "#renderer/lib/chord/inspector.js";
import { isReadAbandoned } from "#renderer/lib/reads/scope.js";
import { commandFailedRefusal, commandFailure } from "#renderer/registries/commands/refusal.js";
import type { PaneAddressOf } from "#renderer/routing/panes/address.js";
import { parsePaneAddress } from "#renderer/routing/panes/parse-address.js";
import type { Announce } from "#renderer/components/LiveAnnouncer/announcer.js";
import { type DaemonReply } from "#renderer/services/daemon/reply.js";
import type { InspectedCheckout } from "#renderer/services/daemon/session/workspace.js";
import type { PaneLayoutStore } from "./store.js";
import { paneMoveAnnouncement } from "./move-announcement.js";
import { adjacentPane, terminalPane, type TerminalPlace } from "./state.js";

/**
 * The palette contributes these acts before any layout exists to act on.
 */
export interface PaneLayoutActs {
  readonly focusNextPane: () => void;
  readonly focusPreviousPane: () => void;
  readonly closeFocusedPane: () => void;
  readonly moveFocusedPaneLeft: () => void;
  readonly moveFocusedPaneRight: () => void;
  readonly moveTerminalUp: () => void;
  readonly moveTerminalDown: () => void;
  readonly toggleAgents: () => void;
  readonly openInspector: (request?: {
    readonly signal: AbortSignal;
    readonly onResolved: (address: PaneAddressOf<"inspector"> | undefined) => void;
  }) => void;
}

/** What the acts reach beyond the layout: the view's focus and the session's workspace. */
export interface PaneLayoutActReach {
  /** Moves DOM focus into a pane and brings it into view; the layout follows the focus. */
  readonly focusPane: (paneId: string) => void;
  /** Reads the checkout the inspector opens on; `undefined` when the session has none. */
  readonly readInspectedCheckout: (
    signal?: AbortSignal,
  ) => Promise<DaemonReply<InspectedCheckout | undefined>>;
}

/** One act, by name. */
export type PaneLayoutActName = Exclude<keyof PaneLayoutActs, "openInspector">;

/** What an act says when the pane layout it reached is focusing nothing. */
export const NO_FOCUSED_PANE_SENTENCE = "No pane is focused.";

/** A portal, editor or held key cannot close Review or a file behind it. */
export function closesPane(
  event: React.KeyboardEvent<HTMLDivElement>,
  kind: BlockPaneKind | undefined,
): boolean {
  return (
    (kind === "diff" || kind === "file") &&
    !event.repeat &&
    isPlainEscape(event.nativeEvent) &&
    isElement(event.target) &&
    event.currentTarget.contains(event.target) &&
    !isEditableTarget(event.target)
  );
}

/**
 * Binds the acts to one pane layout, an announcer and what they reach beyond the layout.
 *
 * Kept out of `PaneLayoutStore`, which holds no opinion about live regions or the document.
 */
export function paneLayoutActsOn(
  layout: PaneLayoutStore,
  announce: Announce,
  reach: PaneLayoutActReach,
): PaneLayoutActs {
  const focusStep = (step: 1 | -1): void => {
    const { panes, focusedPaneId } = layout.snapshot();
    const focused = adjacentPane(panes, focusedPaneId, step);
    if (focused === undefined) {
      // An empty block draws nothing to focus, so there is nothing to say.
      return;
    }
    reach.focusPane(focused.paneId);
    const position = panes.indexOf(focused);
    if (focused.paneId === focusedPaneId) {
      // One pane: cycling lands where it started. Assertive, like a move that did not happen.
      announce(`The ${TITLE_BY_PANE_KIND[focused.kind]} pane is the only pane open.`, "assertive");
      return;
    }
    announce(
      `Focused the ${TITLE_BY_PANE_KIND[focused.kind]} pane, position ` +
        `${String(position + 1)} of ${String(panes.length)}.`,
      "polite",
    );
  };

  const moveStep = (step: 1 | -1): void => {
    const before = layout.snapshot();
    const moved = before.panes.find((pane) => pane.paneId === before.focusedPaneId);
    if (moved === undefined) {
      announce(NO_FOCUSED_PANE_SENTENCE, "assertive");
      return;
    }
    layout.movePane(moved.paneId, step);
    const announcement = paneMoveAnnouncement(before, layout.snapshot(), moved.paneId);
    announce(announcement.message, announcement.politeness);
  };

  const placeTerminal = (place: TerminalPlace): void => {
    const before = layout.snapshot();
    const terminal = terminalPane(before.panes);
    if (terminal === undefined) {
      announce(`The ${TITLE_BY_PANE_KIND.terminal} pane was not moved.`, "assertive");
      return;
    }
    layout.placeTerminal(place);
    const announcement = paneMoveAnnouncement(before, layout.snapshot(), terminal.paneId);
    announce(announcement.message, announcement.politeness);
  };

  return {
    toggleAgents: () => {
      const pane = layout.snapshot().panes.find((candidate) => candidate.kind === "agents");
      if (pane) layout.close(pane.paneId);
      else layout.open({ kind: "agents" });
    },
    focusNextPane: () => {
      focusStep(1);
    },
    focusPreviousPane: () => {
      focusStep(-1);
    },
    closeFocusedPane: () => {
      const { panes, focusedPaneId } = layout.snapshot();
      const closing = panes.find((pane) => pane.paneId === focusedPaneId);
      if (closing === undefined) {
        announce(NO_FOCUSED_PANE_SENTENCE, "assertive");
        return;
      }
      layout.close(closing.paneId);
      announce(`Closed the ${TITLE_BY_PANE_KIND[closing.kind]} pane.`, "polite");
    },
    moveFocusedPaneLeft: () => {
      moveStep(-1);
    },
    moveFocusedPaneRight: () => {
      moveStep(1);
    },
    moveTerminalUp: () => {
      placeTerminal("above");
    },
    moveTerminalDown: () => {
      placeTerminal("below");
    },
    openInspector: (request) => {
      openInspector(layout, reach.readInspectedCheckout, request);
    },
  };
}

/**
 * Resolve a requested open on the session's own layout. A refusal gets the same slot and
 * focus as a successful open.
 */
function openInspector(
  layout: PaneLayoutStore,
  read: PaneLayoutActReach["readInspectedCheckout"],
  request: Parameters<PaneLayoutActs["openInspector"]>[0],
): void {
  const show = (address: PaneAddressOf<"inspector">): void => {
    if (request) request.onResolved(address);
    else layout.open(address);
  };
  const docked = layout.snapshot().panes.find((pane) => pane.kind === "inspector");
  if (docked?.entity) {
    const address = parsePaneAddress("inspector", docked.entity);
    if ("kind" in address && address.kind === "inspector") {
      show(address);
      return;
    }
  }
  void read(request?.signal).then((reply) => {
    if (isReadAbandoned(request?.signal)) return;
    if (reply.status === "refused" || reply.value === undefined) {
      request?.onResolved(undefined);
      if (reply.status === "refused" && reply.refusal.code === "session.notFound") return;
      const refusal =
        reply.status === "refused"
          ? commandFailure("pane-layout", OPEN_INSPECTOR_COMMAND, reply.refusal)
          : commandFailedRefusal("pane-layout", OPEN_INSPECTOR_COMMAND, undefined);
      layout.open({ kind: "inspector", refusal });
      return;
    }
    show({ kind: "inspector", entity: reply.value });
  });
}
