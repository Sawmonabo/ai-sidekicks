// The terminal pane once a session is addressed: the session's shells as a tab strip, read off its
// shell list, the line under the strip with the session's project and tree, the close question and
// the refusal line, and the active tab's shell. Each tab shown since the pane opened keeps its body
// mounted while another tab is shown, so a switch back shows its shell as it stood, with no
// emulator built and no scrollback read again; a body goes with its tab, or with the pane.
//
// Split from `TerminalPane.tsx` because the store hooks may only be called when there is a store.
// Until the list is read, and while the first shell is being opened for a session with none, the
// pane reads `Loading…` under its header after the short delay, since no tab strip is drawn before
// the list says which shells there are; once the last tab is closed it reads `No active terminal`
// above the `+`, which takes the focus when this pane closed that tab. A tab whose command finished
// while it was not shown, the pane shut included, carries a quiet mark until it is shown; nothing
// rings or is said.

import { useId, useLayoutEffect, useMemo, useRef, useState } from "react";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { TerminalId, TerminalListEntry } from "@ai-sidekicks/contracts/terminal";

import { PaneEdge } from "#renderer/components/PaneEdge/PaneEdge.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import { type TabMenuRow } from "#renderer/components/TabStrip/TabMenu.js";
import { TabStrip, type StripTab } from "#renderer/components/TabStrip/TabStrip.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { type SessionStore } from "#renderer/store/session/store.js";
import { useMainProcessState } from "#renderer/store/window/hooks/useMainProcessState.js";
import { type WindowStore } from "#renderer/store/window/store.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { isLinkLoss } from "../link.js";
import { SHELL_HISTORY, ShellHistory } from "../history.js";
import { finishedCommandMarksFor } from "../finished-command-marks.js";
import { useProjectTreeLine } from "../hooks/useProjectTreeLine.js";
import { useSessionShells } from "../hooks/useSessionShells.js";
import { CloseShellQuestion } from "./CloseShellQuestion.js";
import { OpenShellButton } from "./OpenShellButton.js";
import { ShellBody } from "./ShellBody.js";

/** The bridge the shells' streams ride, the session's store, and the window's, for this device. */
export interface SessionTerminalPaneProps {
  readonly bridge: PlatformBridge;
  readonly sessionStore: SessionStore;
  readonly frameStore: WindowStore;
}

/** The session's shell tabs and the active one's body, or the line saying why there is none. */
export function SessionTerminalPane(props: SessionTerminalPaneProps): React.JSX.Element {
  const { bridge, sessionStore, frameStore } = props;
  // The store keys a session by the daemon's own id.
  const sessionId = sessionStore.sessionId as SessionId;
  const thisDeviceId = useMainProcessState(frameStore).negotiation?.deviceId;
  const { isFocused } = useSessionViews();
  const history = sessionStore.heldValues.valueOf(SHELL_HISTORY, () => new ShellHistory());
  const shells = useSessionShells(bridge, sessionId, thisDeviceId, history);
  const projectTreeLine = useProjectTreeLine(bridge, sessionId);
  const clock = useClock();
  const { terminals, activeTerminalId, shownTerminalIds, refusal, openShell, closeShells } = shells;
  const { split } = shells;
  const visible = useMemo(
    () => split ?? (activeTerminalId === undefined ? [] : [activeTerminalId]),
    [split, activeTerminalId],
  );
  useLayoutEffect(() => {
    if (terminals !== undefined && isFocused) {
      history.active = activeTerminalId;
      history.split = split;
      history.keepListed(terminals);
    }
  }, [terminals, activeTerminalId, split, history, isFocused]);
  const splitId = useId();
  const top = useRef<HTMLDivElement>(null);
  const [height, setHeight] = useState<number>();
  const [preview, setPreview] = useState<number>();
  const [isResizing, setIsResizing] = useState(false);
  const finishedCommandMarks = useMemo(
    () => finishedCommandMarksFor(bridge, sessionId),
    [bridge, sessionId],
  );
  const markedTerminalIds = useMemo(
    () => finishedCommandMarks.markedAmong(terminals ?? [], visible),
    [finishedCommandMarks, terminals, visible],
  );
  // Once the strip is on screen, so a render thrown away takes in no tab as seen.
  useLayoutEffect(() => {
    if (terminals !== undefined) {
      finishedCommandMarks.takeInDrawn(terminals, visible);
    }
  }, [finishedCommandMarks, terminals, visible]);
  const tabs = useMemo(
    () =>
      terminals?.map((shell) => stripTabOf(shell, markedTerminalIds.has(shell.terminalId))) ?? [],
    [terminals, markedTerminalIds],
  );
  // In the order first shown, so a reordered strip moves no body.
  const keptShells = useMemo(
    () =>
      shownTerminalIds.flatMap(
        (terminalId) => terminals?.find((shell) => shell.terminalId === terminalId) ?? [],
      ),
    [shownTerminalIds, terminals],
  );
  const closeQuestion =
    shells.heldShellsAsked.length === 0 ? null : (
      <CloseShellQuestion
        heldShells={shells.heldShellsAsked}
        onAnswer={shells.answerCloseQuestion}
      />
    );
  // The code's words, since the service's sentence can name a shell or the session by its id.
  const refusalLine =
    refusal === undefined || isLinkLoss(refusal) ? null : (
      <InlineRefusal
        code={refusal.code}
        detail={refusalCause(refusal.code, undefined, refusal.detail)}
      />
    );

  if (terminals === undefined || (terminals.length === 0 && shells.isOpening)) {
    return (
      <>
        {refusalLine === null ? (
          <LoadingNotice clock={clock} placement="block" title="Loading…" />
        ) : null}
        {refusalLine}
      </>
    );
  }
  if (terminals.length === 0) {
    return (
      <>
        <Nothing
          kind="empty"
          placement="block"
          title="No active terminal"
          action={<OpenShellButton onOpen={openShell} isFocusedOnMount={shells.hasClosedHere} />}
        />
        {refusalLine}
      </>
    );
  }
  return (
    <>
      <TabStrip
        tabs={tabs}
        activeKey={activeTerminalId}
        clock={clock}
        onSelect={shells.selectShell}
        onClose={(terminalId) => {
          closeShells([terminalId]);
        }}
        onReorder={shells.reorderShell}
        menuRowsOf={(terminalId) => closeRowsOf(terminals, terminalId, closeShells)}
        trailing={
          <>
            <button type="button" className="meridian-clickable-word" onClick={shells.toggleSplit}>
              {split === undefined ? "Split terminal" : "Join terminals"}
            </button>
            <OpenShellButton onOpen={openShell} isFocusedOnMount={false} />
          </>
        }
      />
      {projectTreeLine === undefined ? null : (
        <p className="meridian-terminal-pane__tree-line">{projectTreeLine}</p>
      )}
      {closeQuestion}
      {refusalLine}
      <div className="meridian-terminal-pane__shells" data-resizing={isResizing || undefined}>
        {keptShells.map((shell) => {
          const { terminalId } = shell;
          const isTop = split?.[0] === terminalId;
          const isShown = visible.includes(terminalId);
          const isActive = activeTerminalId === terminalId;
          return (
            <div
              key={terminalId}
              hidden={!isShown}
              className="meridian-terminal-pane__shell"
              id={isTop ? splitId : undefined}
              ref={isTop ? top : undefined}
              style={isTop ? { flexBasis: preview ?? height ?? "50%" } : undefined}
              data-top={isTop || undefined}
              onFocusCapture={() => {
                if (!isActive) shells.selectShell(terminalId, false);
              }}
            >
              <ShellBody
                bridge={bridge}
                sessionId={sessionId}
                sessionStore={sessionStore}
                frameStore={frameStore}
                shell={shell}
                history={history}
                isShown={isShown}
                isActive={isActive}
                isFocusedOnOpen={isFocused && terminalId === shells.openedTerminalId}
              />
              {isTop ? (
                <>
                  <span hidden id={splitId + "-name"}>
                    {shell.title}
                  </span>
                  <PaneEdge
                    growKey="ArrowDown"
                    labelledBy={splitId + "-name"}
                    controls={splitId}
                    measure={() => {
                      const sizePx = top.current?.clientHeight ?? 0;
                      const total = top.current?.parentElement?.clientHeight ?? 0;
                      return { sizePx, minimumPx: total / 5, maximumPx: total * 0.8 };
                    }}
                    onPreview={setPreview}
                    onSet={setHeight}
                    onResizingChange={setIsResizing}
                  />
                </>
              ) : null}
            </div>
          );
        })}
      </div>
    </>
  );
}

/** The words that end a marked tab's spoken name, for its dot. */
const FINISHED_COMMAND_WORDS = "Command finished";

// A shell that exited or never started keeps its tab, drawn ended, until its `×` clears it.
function stripTabOf(shell: TerminalListEntry, hasFinishedCommand: boolean): StripTab<TerminalId> {
  return {
    key: shell.terminalId,
    label: shell.title,
    isEnded: shell.status.state !== "running",
    quietMarkWords: hasFinishedCommand ? FINISHED_COMMAND_WORDS : undefined,
  };
}

// A tab's own rows: close it, the others, or those to its right. There is no close-everything row,
// since one press would end every shell in the session, a running server among them.
function closeRowsOf(
  terminals: readonly TerminalListEntry[],
  terminalId: TerminalId,
  closeShells: (terminalIds: readonly TerminalId[]) => void,
): readonly TabMenuRow[] {
  const ids = terminals.map((shell) => shell.terminalId);
  const others = ids.filter((listed) => listed !== terminalId);
  const toTheRight = ids.slice(ids.indexOf(terminalId) + 1);
  return [
    {
      label: "Close",
      onPress: () => {
        closeShells([terminalId]);
      },
    },
    {
      label: "Close others",
      onPress: () => {
        closeShells(others);
      },
      disabledReason: others.length === 0 ? "This is the only terminal." : undefined,
    },
    {
      label: "Close to the right",
      onPress: () => {
        closeShells(toTheRight);
      },
      disabledReason:
        toTheRight.length === 0 ? "No terminals to the right of this one." : undefined,
    },
  ];
}
