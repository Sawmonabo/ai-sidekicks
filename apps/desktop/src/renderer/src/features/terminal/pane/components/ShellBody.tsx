// A failed start keeps an ended tab. A running or exited shell keeps its emulator and output
// subscription even when hidden, so switches preserve selection, history and pending writes.

import { useEffect, useMemo, useState } from "react";

import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { TerminalListEntry } from "@ai-sidekicks/contracts/terminal";

import { processEndLine } from "#shared/signal-words.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { useOpenWebLink } from "#renderer/services/daemon/session/hooks/useOpenWebLink.js";
import { useDeviceName } from "#renderer/services/daemon/hooks/useDeviceList.js";
import { refusalCause } from "#renderer/lib/code-words.js";
import type { FigureSentencePart } from "#renderer/lib/figure-sentence.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { type SessionStore } from "#renderer/store/session/store.js";
import { selectStandingEvents } from "#renderer/store/session/selectors.js";
import { useMainProcessState } from "#renderer/store/window/hooks/useMainProcessState.js";
import { type WindowStore } from "#renderer/store/window/store.js";
import { XtermMountPoint } from "../../emulator/components/XtermMountPoint.js";
import type { TerminalGridSize } from "../../emulator/xterm/adapter.js";
import { LeaseLine } from "../../lease/components/LeaseLine.js";
import { useStopRun } from "../../lease/hooks/useStopRun.js";
import { useTakeShell } from "../../lease/hooks/useTakeShell.js";
import {
  canTypeIntoShell,
  projectTerminalLease,
  type TerminalLeaseState,
} from "../../lease/state.js";
import { useOpenOutputFocused } from "../hooks/useOpenOutputFocused.js";
import { useShellFocus, type TakeShellFocus } from "../hooks/useShellFocus.js";
import { usePasteEndedLine } from "../hooks/usePasteEndedLine.js";
import type { ShellHistory } from "../history.js";
import { ShellScreen } from "./ShellScreen.js";
import { useShellAppearance } from "../hooks/useShellAppearance.js";
import { useShellOutput } from "../hooks/useShellOutput.js";

/** The shell body's accessible name. */
const TERMINAL_OUTPUT_LABEL = "Terminal output";

/** The shell to show, the bridge its streams ride, the stores its lease is read from. */
export interface ShellBodyProps {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly sessionStore: SessionStore;
  readonly frameStore: WindowStore;
  readonly shell: TerminalListEntry;
  /** Whether the shell's tab is the active one, so the body is on screen. */
  readonly isShown: boolean;
  readonly isActive: boolean;
  readonly history: ShellHistory;
  /** Whether the body takes the focus once its emulator is on screen: a shell this pane opened. */
  readonly takeFocus: TakeShellFocus | undefined;
}

/** One shell's lease line, live emulator, exit line and refusal line, or why it did not start. */
export function ShellBody(props: ShellBodyProps): React.JSX.Element | null {
  const { shell, isShown } = props;
  if (shell.status.state === "didNotStart") {
    return !isShown ? null : (
      <Nothing
        kind="error"
        placement="block"
        title={["Couldn't start terminal · ", ...startFailureWords(shell.status.cause)]}
      />
    );
  }
  return <StartedShellBody {...props} />;
}

function startFailureWords(
  cause: Extract<TerminalListEntry["status"], { state: "didNotStart" }>["cause"],
): readonly FigureSentencePart[] {
  switch (cause.kind) {
    case "systemLimitReached":
      return ["System limit reached"];
    case "workingFolderGone":
      return ["Working folder gone"];
    case "serviceStopping":
      return ["Background service stopping"];
    case "diskFull":
      return ["Disk full"];
    case "workingFolderAccessDenied":
      return ["No access to working folder"];
    case "programNotFound":
      return [{ wire: cause.program }, " was not found"];
    case "other":
      return ["Background service error"];
  }
}

function StartedShellBody(props: ShellBodyProps): React.JSX.Element {
  const { bridge, sessionId, sessionStore, frameStore, shell, isShown, takeFocus } = props;
  const { terminalId, status } = shell;
  const standingEvents = useSessionStore(sessionStore, selectStandingEvents);
  // An unlinked report carries no handshake. Keep typing into the same device's queue until
  // a new link says who it is, including while the service restarts.
  const { deviceId: negotiatedId, remote } = useMainProcessState(frameStore);
  const readOnly = remote?.state === "machineBehind" || remote?.state === "clientBehind";
  const [thisDeviceId, setThisDeviceId] = useState(negotiatedId);
  if (negotiatedId !== undefined && negotiatedId !== thisDeviceId) {
    setThisDeviceId(negotiatedId);
  }
  const output = useShellOutput(bridge, { sessionId, terminalId });
  const clock = useClock();
  const openLink = useOpenWebLink(bridge, frameStore, sessionStore);
  const [linkRefusal, setLinkRefusal] = useState<Refusal | undefined>(undefined);
  const [gridSize, setGridSize] = useState<TerminalGridSize | undefined>(undefined);

  // The selector returns the stored array, so the fold reruns only when its identity changes.
  const lease: TerminalLeaseState = useMemo(
    () =>
      projectTerminalLease(standingEvents, {
        terminalId,
        thisDeviceId,
        listedLease:
          output.lease !== undefined && output.lease.leaseVersion > shell.leaseVersion
            ? output.lease
            : shell,
      }),
    [terminalId, thisDeviceId, standingEvents, shell, output.lease],
  );
  const { outputSubscriptionId, resizeShell } = output;
  const { adapter, attach } = useOpenOutputFocused(
    output.openOutput,
    takeFocus,
    props.history,
    terminalId,
  );
  const isHeldHere = !readOnly && lease.holder === "held-by-this-device";
  const exitCode = status.state === "exited" ? status.exitCode : output.exitCode;
  const hasExited = exitCode !== undefined;
  const isWriteEnabled =
    !readOnly &&
    canTypeIntoShell(lease.holder) &&
    output.isFollowing &&
    !output.inputBlocked &&
    !hasExited;
  const appearanceRefusal = useShellAppearance(
    bridge,
    { sessionId, terminalId },
    isShown ? adapter : undefined,
    isShown && isHeldHere && !hasExited ? outputSubscriptionId : undefined,
  );
  const pasteEndedLine = usePasteEndedLine(output.refusal, isHeldHere);

  // A take moves the hold here, so the size goes again then even if the grid did not change.
  useEffect(() => {
    if (isShown && isHeldHere && !hasExited && outputSubscriptionId && gridSize !== undefined) {
      resizeShell(gridSize);
    }
  }, [isShown, isHeldHere, hasExited, outputSubscriptionId, gridSize, resizeShell]);

  // Until the first frame, which says who holds the shell, the loading line stands alone under the
  // strip.
  return (
    <>
      {!isShown || hasExited || !output.hasOutput || outputSubscriptionId === undefined ? null : (
        <ShellLeaseLine
          key={outputSubscriptionId}
          readOnly={readOnly}
          focusShell={
            props.isActive && isWriteEnabled && adapter ? () => adapter.focus() : undefined
          }
          bridge={bridge}
          sessionId={sessionId}
          sessionStore={sessionStore}
          shell={shell}
          outputSubscriptionId={outputSubscriptionId}
          lease={lease}
        />
      )}
      {isShown && output.inputBlocked && !hasExited && (
        <AnnouncedLine
          element="p"
          className="meridian-terminal-pane__paste-line"
          words="Couldn't queue input · Typing paused until the terminal catches up"
          politeness="assertive"
        />
      )}
      {!isShown || !pasteEndedLine.isShown ? null : (
        <AnnouncedLine
          element="p"
          className="meridian-terminal-pane__paste-line"
          words="Couldn't finish paste · Terminal taken"
          politeness="polite"
        />
      )}
      <ShellScreen
        adapter={adapter}
        history={props.history}
        terminalId={terminalId}
        bridge={bridge}
        sessionStore={sessionStore}
        isActive={props.isActive}
        isShown={isShown}
        isWriteEnabled={isWriteEnabled}
        typeKeys={output.typeKeys}
      >
        {(onKeystroke) => (
          <XtermMountPoint
            terminalId={terminalId}
            isWriteEnabled={isWriteEnabled}
            isAwaitingOutput={!output.hasOutput && output.refusal === undefined}
            isShown={isShown}
            label={TERMINAL_OUTPUT_LABEL}
            clock={clock}
            onActivateLink={(url) => {
              void openLink(new URL(url)).then(setLinkRefusal);
            }}
            onKeystroke={onKeystroke}
            onPaste={output.pasteText}
            onGridResize={setGridSize}
            openOutput={attach}
          />
        )}
      </ShellScreen>
      {appearanceRefusal ? <InlineRefusal {...appearanceRefusal} /> : null}
      {isShown && linkRefusal ? <InlineRefusal {...linkRefusal} /> : null}
      {isShown && exitCode !== undefined ? (
        <p className="meridian-terminal-pane__exit-line">
          {processEndLine({ kind: "exitCode", exitCode })}
        </p>
      ) : null}
      {!isShown || output.refusal === undefined || pasteEndedLine.isPasteDropped ? null : (
        <InlineRefusal
          code={output.refusal.code}
          detail={refusalCause(output.refusal.code, undefined, output.refusal.detail)}
        />
      )}
    </>
  );
}

// The take is bound to the pane's own output subscription, so the line is drawn once it is open.
function ShellLeaseLine(props: {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly sessionStore: SessionStore;
  readonly shell: TerminalListEntry;
  readonly outputSubscriptionId: SubscriptionId;
  readonly lease: TerminalLeaseState;
  readonly readOnly: boolean;
  readonly focusShell: (() => void) | undefined;
}): React.JSX.Element | null {
  const { bridge, sessionId, sessionStore, shell, outputSubscriptionId, lease } = props;
  // The forced take and the lease broadcast can arrive in either order. Keep the
  // original gesture only for this visible shell on this output subscription.
  const reserve = useShellFocus(sessionId);
  const [accepted, setAccepted] = useState<{
    focus: TakeShellFocus;
    previous: TerminalLeaseState["holderDeviceId"];
  }>();
  const takeShell = useTakeShell(
    bridge,
    { sessionId, terminalId: shell.terminalId, outputSubscriptionId },
    lease.holderDeviceId,
    () => {
      const focus = reserve();
      return () => setAccepted({ focus, previous: lease.holderDeviceId });
    },
  );
  const { focusShell } = props;
  useEffect(() => {
    if (!accepted || lease.holderDeviceId === accepted.previous) return;
    if (accepted.focus() && lease.holder === "held-by-this-device") focusShell?.();
  }, [accepted, lease.holderDeviceId, lease.holder, focusShell]);
  const stopRun = useStopRun(bridge, sessionId, lease);
  const deviceName = useDeviceName(
    lease.holder === "held-by-another-device" ? (lease.holderDeviceId ?? undefined) : undefined,
  );
  return (
    <LeaseLine
      bridge={bridge}
      sessionStore={sessionStore}
      state={lease}
      readOnly={props.readOnly}
      deviceName={deviceName}
      takeShell={takeShell}
      stopRun={stopRun}
    />
  );
}
