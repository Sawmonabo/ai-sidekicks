// A session's shells as the pane reads them, kept current off the shell list for the session on
// screen, with the tab this pane shows. Opening the pane reads the shells the session really has,
// and a fresh shell is opened only when that first read finds none running. A shell that exits
// during the visit keeps its tab. Closing the last tab leaves the pane empty.
//
// The pane returns to its previous active tab when it still exists. A shell this pane opened
// takes the focus once the list carries it. Each tab shown since the pane
// opened is kept, so its shell's body keeps its screen while another tab is shown, until the list
// drops it; a shell the list drops is let go of what is held for it.
//
// A close of a shell another of the person's devices holds is asked first: the shells held
// elsewhere wait on the person's answer and go with `force` once they confirm. A close the daemon
// refuses because another device took the shell meanwhile is asked the same way.

import { useCallback, useEffect, useLayoutEffect, useRef } from "react";

import type { RefusalCode } from "@ai-sidekicks/contracts/jsonrpc/refusal";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { TerminalId, TerminalListEntry } from "@ai-sidekicks/contracts/terminal";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { followShellList, type ShellListFrame } from "#renderer/services/daemon/terminal/list.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { PaneOpenRequests } from "#renderer/store/window/pane-open-requests.js";
import { tabIdOf, type ShellHistory } from "../history.js";
import { isLinkLoss } from "../link.js";
import { forgetUnlistedShells } from "../bridge-shells.js";
import { useShellFocus, type TakeShellFocus } from "./useShellFocus.js";

/** The session's shells in tab order and the one shown, with the acts the tab strip sends. */
export interface SessionShells {
  /** The shells in tab order, `undefined` until the list is read. */
  readonly terminals: readonly TerminalListEntry[] | undefined;
  /** The shell the pane shows, `undefined` while no tab is active. */
  readonly activeTerminalId: TerminalId | undefined;
  /** The listed shells whose tab has been shown since the pane opened, in the order first shown. */
  readonly shownTerminalIds: readonly TerminalId[];
  /** The pair on screen, in top-to-bottom order, while the pane is split. */
  readonly split: ShellPair | undefined;
  readonly toggleSplit: () => void;
  /** The active shell or, after closing the last tab, the empty pane's plus. */
  readonly takeFocus: TakeShellFocus | undefined;
  /** Whether a shell this pane asked for is not yet on the list. */
  readonly isOpening: boolean;
  /** The shells another device holds whose close waits on the person's answer. */
  readonly heldShellsAsked: readonly TerminalListEntry[];
  /** Why the list could not be opened again, or a shell could not be opened, closed or moved. */
  readonly refusal: Refusal | undefined;
  readonly selectShell: (terminalId: TerminalId, focusBody?: boolean) => void;
  /** Open another shell and show it once the list carries it. */
  readonly openShell: () => void;
  /**
   * Close the shells' tabs and end their shells; a tab goes when the list drops it. Shells another
   * device holds are asked about first.
   */
  readonly closeShells: (terminalIds: readonly TerminalId[]) => void;
  /** The person's answer to the close question: close the held shells, or keep them. */
  readonly answerCloseQuestion: (isConfirmed: boolean) => void;
  /** Move a shell to `toIndex` in the list without it, answering the refusal if it is refused. */
  readonly reorderShell: (terminalId: TerminalId, toIndex: number) => Promise<Refusal | undefined>;
}

/**
 * Follow the session's shells. Only a deliberate open starts one on an empty first read.
 * `thisDeviceId` tells another device's hold from this device's; until it is known a close is sent
 * unasked and a refusal for another device's hold asks then.
 */
export function useSessionShells(
  bridge: PlatformBridge,
  sessionId: SessionId,
  thisDeviceId: string | undefined,
  history: ShellHistory,
  isPassive: boolean,
  requests: PaneOpenRequests | undefined,
): SessionShells {
  const { value, publish: publishState } = useSubjectScopedState<SessionShellsState>(
    bridge,
    sessionId,
    () => ({
      ...UNREAD_SESSION_SHELLS,
      activeTerminalId: history.active,
      split: history.split,
      shownTerminalIds: history.split ?? [],
    }),
  );
  // Every change keeps the shown tabs to the listed ones and adds the active one.
  const publish = useCallback(
    (
      update: (current: SessionShellsState) => SessionShellsState,
      listing?: readonly TerminalListEntry[],
    ) => {
      publishState((current) => {
        // Restore the focused half before an awaited tab can take its place.
        const view = listing ? restoreLayout(current, listing) : current;
        return withActiveShellShown(update(view), view.activeTerminalId);
      });
    },
    [publishState],
  );

  // The list can show and lose a shell before its open reply identifies it.
  const newestOpen = useRef<Set<TerminalId> | undefined>(undefined);
  const confirmOpen = useRef<((id: TerminalId) => void) | undefined>(undefined);
  const handoff = useRef<{ sessionId: SessionId; terminalId: TerminalId } | undefined>(undefined);
  const reserveFocus = useShellFocus(sessionId);
  const visitFocus = useRef<TakeShellFocus | undefined>(undefined);
  useLayoutEffect(() => {
    visitFocus.current = isPassive ? undefined : reserveFocus(true);
  }, [reserveFocus, sessionId, isPassive]);
  useLayoutEffect(
    () =>
      requests?.onTerminal(sessionId, (terminalId) => {
        handoff.current = { sessionId, terminalId };
        newestOpen.current = undefined;
        const focus = reserveFocus();
        publish((current) => afterOpen(current, terminalId, focus));
      }),
    [sessionId, requests, publish, reserveFocus],
  );
  const requestShell = useCallback(
    (
      focus: TakeShellFocus | undefined,
      options?: { splitFrom: TerminalId } | { endedOnArrival: TerminalId[] },
    ) => {
      const splitFrom = options && "splitFrom" in options ? options.splitFrom : undefined;
      const listed = new Set<TerminalId>();
      newestOpen.current = listed;
      publish((current) => ({
        ...current,
        openingCount: current.openingCount + 1,
        awaitedTerminalId: undefined,
        splitFrom: undefined,
        focus: undefined,
        refusal: undefined,
      }));
      void callDaemon(bridge, "terminal.open", {
        sessionId,
        clientIdempotencyKey: crypto.randomUUID(),
        ...(options && "endedOnArrival" in options ? options : {}),
      }).then((reply) => {
        publish((current) => {
          const settled = { ...current, openingCount: current.openingCount - 1 };
          const newest = newestOpen.current === listed;
          if (newest) newestOpen.current = undefined;
          if (reply.status === "refused") {
            return { ...settled, refusal: reply.refusal };
          }
          // An earlier reply cannot take focus back from a more recent press.
          if (!newest) return settled;
          const { terminalId } = reply.value;
          // The list frame and the reply race; whichever comes second makes the tab active.
          return afterOpen(settled, terminalId, focus, splitFrom, listed.has(terminalId));
        });
      });
    },
    [bridge, publish, sessionId],
  );

  const openShell = useCallback(() => requestShell(reserveFocus()), [requestShell, reserveFocus]);
  const toggleSplit = useCallback(() => {
    const { activeTerminalId, split, terminals } = value;
    if (activeTerminalId === undefined) return;
    if (split !== undefined) {
      publish((current) => ({ ...current, split: undefined }));
      return;
    }
    const other = terminals?.find((shell) => shell.terminalId !== activeTerminalId);
    const focus = reserveFocus();
    if (other === undefined) {
      requestShell(focus, { splitFrom: tabIdOf(terminals, activeTerminalId) });
      return;
    }
    newestOpen.current = undefined;
    publish((current) => ({
      ...current,
      split: [activeTerminalId, other.terminalId],
      activeTerminalId: other.terminalId,
      awaitedTerminalId: undefined,
      splitFrom: undefined,
      focus,
    }));
  }, [value, requestShell, publish, reserveFocus]);

  useEffect(() => {
    let isFirstRead = true;
    const endedOnArrival = new Set<TerminalId>();
    let checking =
      handoff.current?.sessionId === sessionId ? handoff.current.terminalId : undefined;
    function receive(frame: ShellListFrame): void {
      if (frame.kind === "reopenRefusal") {
        if (!isLinkLoss(frame.refusal)) {
          publish((current) => ({ ...current, refusal: frame.refusal }));
        }
        return;
      }
      forgetUnlistedShells(
        bridge,
        sessionId,
        frame.terminals.map((shell) => shell.terminalId),
      );
      // This pane omits earlier exits. Another pane may still be reading them, so only
      // the complete listing above can retire the shared streams. A requested handoff
      // stays visible even when the transferred program has already finished.
      const requested =
        handoff.current?.sessionId === sessionId ? handoff.current.terminalId : checking;
      if (isFirstRead || endedOnArrival.size > 0) {
        for (const shell of frame.terminals) {
          if (
            shell.status.state === "running" ||
            shell.terminalId === requested ||
            (requested !== undefined && shell.restoredTabId === requested)
          )
            endedOnArrival.delete(shell.terminalId);
          else if (isFirstRead) endedOnArrival.add(shell.terminalId);
        }
      }
      const terminals = endedOnArrival.size
        ? frame.terminals.filter((shell) => !endedOnArrival.has(shell.terminalId))
        : frame.terminals;
      if (newestOpen.current) {
        for (const shell of terminals) {
          newestOpen.current.add(shell.terminalId);
          if (shell.restoredTabId !== undefined) newestOpen.current.add(shell.restoredTabId);
        }
      }
      const deliberateOpen = isFirstRead && !isPassive && requested === undefined;
      const focus = deliberateOpen ? visitFocus.current : undefined;
      publish((view) => {
        const vanished =
          checking !== undefined &&
          view.awaitedTerminalId === checking &&
          !terminals.some((shell) => shell.terminalId === view.awaitedTerminalId);
        return {
          ...view,
          ...activeShellAfter(view, terminals, focus),
          ...(vanished && { awaitedTerminalId: undefined, splitFrom: undefined }),
          terminals,
          heldTerminalIdsAsked: view.heldTerminalIdsAsked.filter((asked) =>
            terminals.some((shell) => shell.terminalId === asked),
          ),
        };
      }, terminals);
      if (deliberateOpen && terminals.length === 0) {
        requestShell(focus, { endedOnArrival: [...endedOnArrival] });
      }
      handoff.current = undefined;
      checking = undefined;
      isFirstRead = false;
    }
    let release = followShellList(bridge, sessionId, receive);
    confirmOpen.current = (id) => {
      if (checking === id) return;
      release();
      checking = id;
      release = followShellList(bridge, sessionId, receive);
    };
    return () => {
      confirmOpen.current = undefined;
      release();
    };
  }, [bridge, requestShell, publish, sessionId, isPassive]);

  // Only a subscription started after the reply can prove an unseen shell is gone.
  // An older frame that omits it may still be on the way when the reply arrives.
  useEffect(() => {
    if (value.awaitedTerminalId !== undefined) confirmOpen.current?.(value.awaitedTerminalId);
  }, [bridge, sessionId, isPassive, value.awaitedTerminalId]);

  const selectShell = useCallback(
    (terminalId: TerminalId, focusBody = true) => {
      newestOpen.current = undefined;
      const focus = focusBody ? reserveFocus() : undefined;
      publish((current) => ({
        ...current,
        activeTerminalId: terminalId,
        awaitedTerminalId: undefined,
        splitFrom: undefined,
        focus,
      }));
    },
    [publish, reserveFocus],
  );

  const sendClose = useCallback(
    (terminalId: TerminalId, isForced: boolean) => {
      void callDaemon(bridge, "terminal.close", {
        sessionId,
        terminalId,
        ...(isForced ? { force: true } : {}),
      }).then((reply) => {
        // A successful sibling must leave this batch's refusal visible in either reply order.
        if (reply.status === "served") return;
        publish((current) => {
          if (reply.refusal.code !== HELD_BY_OTHER_DEVICE || isForced) {
            return { ...current, refusal: reply.refusal };
          }
          // Another device took the shell after the list was read: ask, as for a listed hold, once.
          return current.heldTerminalIdsAsked.includes(terminalId)
            ? current
            : { ...current, heldTerminalIdsAsked: [...current.heldTerminalIdsAsked, terminalId] };
        });
      });
    },
    [bridge, publish, sessionId],
  );
  const terminals = value.terminals;
  const closeShells = useCallback(
    (terminalIds: readonly TerminalId[]) => {
      const held = terminalIds.filter((terminalId) =>
        isHeldByAnotherDevice(
          terminals?.find((shell) => shell.terminalId === terminalId),
          thisDeviceId,
        ),
      );
      const closing = { terminalIds, focus: reserveFocus() };
      // Joined to a question still open, so a shell already asked about stays asked.
      publish((current) => ({
        ...current,
        closing,
        refusal: undefined,
        heldTerminalIdsAsked: [
          ...current.heldTerminalIdsAsked,
          ...held.filter((terminalId) => !current.heldTerminalIdsAsked.includes(terminalId)),
        ],
      }));
      for (const terminalId of terminalIds) {
        if (!held.includes(terminalId)) {
          sendClose(terminalId, false);
        }
      }
    },
    [publish, sendClose, terminals, thisDeviceId, reserveFocus],
  );
  const heldTerminalIdsAsked = value.heldTerminalIdsAsked;
  const answerCloseQuestion = useCallback(
    (isConfirmed: boolean) => {
      const closing = isConfirmed
        ? { terminalIds: heldTerminalIdsAsked, focus: reserveFocus() }
        : undefined;
      publish((current) => ({ ...current, heldTerminalIdsAsked: [], closing }));
      if (isConfirmed) {
        for (const terminalId of heldTerminalIdsAsked) {
          sendClose(terminalId, true);
        }
      }
    },
    [heldTerminalIdsAsked, publish, sendClose, reserveFocus],
  );

  const reorderShell = useCallback(
    async (terminalId: TerminalId, toIndex: number): Promise<Refusal | undefined> => {
      const others = (terminals ?? [])
        .map((shell) => shell.terminalId)
        .filter((listed) => listed !== terminalId);
      // The moved shell is always in the order, so it is never empty.
      const terminalIds = [...others.slice(0, toIndex), terminalId, ...others.slice(toIndex)] as [
        TerminalId,
        ...TerminalId[],
      ];
      const reply = await callDaemon(bridge, "terminal.reorder", { sessionId, terminalIds });
      if (reply.status === "refused") return reply.refusal;
      publish((current) =>
        current.terminals?.some((shell) => shell.terminalId === terminalId)
          ? { ...current, activeTerminalId: terminalId, focus: undefined }
          : current,
      );
      return undefined;
    },
    [bridge, sessionId, terminals, publish],
  );

  return {
    terminals,
    split: value.split,
    toggleSplit,
    activeTerminalId: value.activeTerminalId,
    shownTerminalIds: value.shownTerminalIds,
    takeFocus: value.awaitedTerminalId === undefined ? value.focus : undefined,
    isOpening: value.openingCount > 0 || value.awaitedTerminalId !== undefined,
    heldShellsAsked: (terminals ?? []).filter((shell) =>
      heldTerminalIdsAsked.includes(shell.terminalId),
    ),
    refusal: value.refusal,
    selectShell,
    openShell,
    closeShells,
    answerCloseQuestion,
    reorderShell,
  };
}

/** The refusal the daemon gives an unforced close of a shell another device holds. */
const HELD_BY_OTHER_DEVICE: RefusalCode = "terminal.control.heldByOther";

type ShellPair = readonly [TerminalId, TerminalId];

/** What the hook holds: the list, the tabs it shows and asks about, its opens, and the refusal. */
interface SessionShellsState {
  readonly terminals: readonly TerminalListEntry[] | undefined;
  readonly activeTerminalId: TerminalId | undefined;
  readonly shownTerminalIds: readonly TerminalId[];
  readonly split: ShellPair | undefined;
  readonly splitFrom: TerminalId | undefined;
  /** A shell this pane opened that the list does not carry yet. */
  readonly awaitedTerminalId: TerminalId | undefined;
  readonly focus: TakeShellFocus | undefined;
  readonly closing:
    | { readonly terminalIds: readonly TerminalId[]; readonly focus: TakeShellFocus }
    | undefined;
  readonly openingCount: number;
  readonly heldTerminalIdsAsked: readonly TerminalId[];
  readonly refusal: Refusal | undefined;
}

const UNREAD_SESSION_SHELLS: SessionShellsState = {
  terminals: undefined,
  activeTerminalId: undefined,
  shownTerminalIds: [],
  split: undefined,
  splitFrom: undefined,
  awaitedTerminalId: undefined,
  focus: undefined,
  closing: undefined,
  openingCount: 0,
  heldTerminalIdsAsked: [],
  refusal: undefined,
};

// A run's hold refuses the close outright, so only a device's hold that is not this one is asked.
function isHeldByAnotherDevice(
  shell: TerminalListEntry | undefined,
  thisDeviceId: string | undefined,
): boolean {
  const holder = shell?.holder ?? null;
  return (
    holder !== null &&
    holder.holderRunId === undefined &&
    thisDeviceId !== undefined &&
    holder.holderDeviceId !== thisDeviceId
  );
}

// A restored split can introduce both processes in the same list, before either body is shown.
function withActiveShellShown(
  state: SessionShellsState,
  previous: TerminalId | undefined,
): SessionShellsState {
  const { terminals, activeTerminalId, shownTerminalIds } = state;
  const listed = terminals && new Set(terminals.map((shell) => shell.terminalId));
  const shown = shownTerminalIds.filter((id) => !listed || listed.has(id));
  for (const id of state.split ?? []) {
    if (listed?.has(id) && !shown.includes(id)) shown.push(id);
  }
  if (activeTerminalId !== undefined && !shown.includes(activeTerminalId))
    shown.push(activeTerminalId);
  const isUnchanged =
    shown.length === shownTerminalIds.length &&
    shown.every((terminalId, index) => terminalId === shownTerminalIds[index]);
  let split = state.split;
  if (split !== undefined) {
    if (!split.every((id) => shown.includes(id))) split = undefined;
    else if (activeTerminalId !== undefined && !split.includes(activeTerminalId)) {
      // Switching tabs replaces only the half that had focus.
      split = previous === split[0] ? [activeTerminalId, split[1]] : [split[0], activeTerminalId];
    }
  }
  return isUnchanged && split === state.split
    ? state
    : { ...state, split, shownTerminalIds: isUnchanged ? shownTerminalIds : shown };
}

// Open replies can name the original tab after its replacement has already been listed.
function listedTerminalId(
  terminals: readonly TerminalListEntry[] | undefined,
  tab: TerminalId,
): TerminalId | undefined {
  return terminals?.find((shell) => shell.terminalId === tab || shell.restoredTabId === tab)
    ?.terminalId;
}

function afterOpen(
  current: SessionShellsState,
  terminalId: TerminalId,
  focus: TakeShellFocus | undefined,
  splitFrom?: TerminalId,
  wasListed = false,
): SessionShellsState {
  const listed = listedTerminalId(current.terminals, terminalId);
  const source =
    splitFrom === undefined ? undefined : listedTerminalId(current.terminals, splitFrom);
  if (listed !== undefined) {
    return { ...current, ...shownAfterOpen(listed, source), focus };
  }
  if (wasListed) return { ...current, focus: current.focus ?? focus };
  return { ...current, awaitedTerminalId: terminalId, splitFrom: source ?? splitFrom, focus };
}

function shownAfterOpen(
  terminalId: TerminalId,
  splitFrom: TerminalId | undefined,
): Partial<SessionShellsState> {
  return {
    ...(splitFrom === undefined ? {} : { split: [splitFrom, terminalId] as const }),
    splitFrom: undefined,
    activeTerminalId: terminalId,
    awaitedTerminalId: undefined,
  };
}

// Only remap view state. A reply may have named a tab just before its first list was lost.
// Never retarget a pending close, control change or input binding.
function restoreLayout(
  current: SessionShellsState,
  terminals: readonly TerminalListEntry[],
): SessionShellsState {
  if (!terminals.some((entry) => entry.restoredTabId !== undefined)) return current;
  const idNow = (id: TerminalId): TerminalId => {
    const tab = tabIdOf(current.terminals, id);
    return listedTerminalId(terminals, tab) ?? id;
  };
  const { activeTerminalId, awaitedTerminalId, split, splitFrom } = current;
  const active = activeTerminalId === undefined ? undefined : idNow(activeTerminalId);
  const awaited = awaitedTerminalId === undefined ? undefined : idNow(awaitedTerminalId);
  const source = splitFrom === undefined ? undefined : idNow(splitFrom);
  const pair: ShellPair | undefined = split && [idNow(split[0]), idNow(split[1])];
  if (
    active === activeTerminalId &&
    awaited === awaitedTerminalId &&
    source === splitFrom &&
    pair?.[0] === split?.[0] &&
    pair?.[1] === split?.[1]
  ) {
    return current;
  }
  return {
    ...current,
    activeTerminalId: active,
    awaitedTerminalId: awaited,
    splitFrom: source,
    split: pair,
  };
}

// A closed active tab hands over to the tab that took its place, else the one before it.
function activeShellAfter(
  current: SessionShellsState,
  terminals: readonly TerminalListEntry[],
  firstFocus: TakeShellFocus | undefined,
): Partial<SessionShellsState> {
  const isListed = (terminalId: TerminalId | undefined): boolean =>
    terminals.some((shell) => shell.terminalId === terminalId);
  const { activeTerminalId, awaitedTerminalId, closing } = current;
  if (awaitedTerminalId !== undefined && isListed(awaitedTerminalId)) {
    return shownAfterOpen(awaitedTerminalId, current.splitFrom);
  }
  if (isListed(activeTerminalId)) {
    return firstFocus ? { focus: firstFocus } : {};
  }
  const closedIndex =
    current.terminals?.findIndex((shell) => shell.terminalId === activeTerminalId) ?? -1;
  const neighbor =
    terminals.find((shell) => current.split?.includes(shell.terminalId)) ??
    terminals[Math.min(Math.max(closedIndex, 0), terminals.length - 1)];
  return {
    activeTerminalId: neighbor?.terminalId,
    awaitedTerminalId,
    focus:
      awaitedTerminalId !== undefined
        ? current.focus
        : activeTerminalId && closing?.terminalIds.includes(activeTerminalId)
          ? closing.focus
          : firstFocus,
  };
}
