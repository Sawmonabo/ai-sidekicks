// One shell on screen: its emulator fed with its live output, reading `Loading…` until the first
// frame arrives unless a refusal stands, then its lease line above the emulator, under it the line
// saying the service ended this pane's paste, the line saying its program exited, and the line
// saying why its stream, another write or a size was refused. A shell that did not start draws
// only its cause with `Try again`; that cause is the daemon's own words for why, which carry no
// code. A shell this pane opened takes the focus. A body whose tab is not the active one draws
// nothing but keeps its emulator and its output stream, so its screen is whole when its tab is
// shown again.
//
// The write gate opens on the lease folded from the shell list's holder and the session's standing
// events against this device's id, once the pane's own output feed is followed, since every write
// is bound to its subscription; through a re-open what is typed waits for the new one. Until this
// device's id is known another device's hold, or this device's own, reads as not yet read and the
// body stays read-only. A shell whose program exited takes no input. Only while this device holds
// the shell is its grid's size handed to the shell.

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
import { refusalCause } from "#renderer/lib/code-words.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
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
import { usePasteEndedLine } from "../hooks/usePasteEndedLine.js";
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
  /** Whether the body takes the focus once its emulator is on screen: a shell this pane opened. */
  readonly isFocusedOnOpen: boolean;
  /** Opens a fresh shell in place of one that did not start. */
  readonly onTryAgain: () => void;
}

/** One shell's lease line, live emulator, exit line and refusal line, or why it did not start. */
export function ShellBody(props: ShellBodyProps): React.JSX.Element | null {
  const { shell, isShown, onTryAgain } = props;
  if (shell.status.state === "didNotStart") {
    return !isShown ? null : (
      <Nothing
        kind="error"
        placement="block"
        title={`Couldn't start terminal · ${shell.status.cause}`}
        action={<TryAgainButton onPress={onTryAgain} />}
      />
    );
  }
  return <StartedShellBody {...props} />;
}

function StartedShellBody(props: ShellBodyProps): React.JSX.Element {
  const { bridge, sessionId, sessionStore, frameStore, shell, isShown, isFocusedOnOpen } = props;
  const { terminalId, status } = shell;
  const standingEvents = useSessionStore(sessionStore, selectStandingEvents);
  const thisDeviceId = useMainProcessState(frameStore).negotiation?.deviceId;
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
        listedLease: { holder: shell.holder, leaseVersion: shell.leaseVersion },
      }),
    [terminalId, thisDeviceId, standingEvents, shell.holder, shell.leaseVersion],
  );
  const { outputSubscriptionId, resizeShell } = output;
  const openOutput = useOpenOutputFocused(output.openOutput, isFocusedOnOpen);
  const isHeldHere = lease.holder === "held-by-this-device";
  const hasExited = status.state === "exited";
  const pasteEndedLine = usePasteEndedLine(output.refusal, isHeldHere);

  // A take moves the hold here, so the size goes again then even if the grid did not change.
  useEffect(() => {
    if (isHeldHere && !hasExited && gridSize !== undefined) {
      resizeShell(gridSize);
    }
  }, [isHeldHere, hasExited, gridSize, resizeShell]);

  // Until the first frame, which says who holds the shell, the loading line stands alone under the
  // strip.
  return (
    <>
      {!isShown || !output.hasOutput || outputSubscriptionId === undefined ? null : (
        <ShellLeaseLine
          bridge={bridge}
          sessionId={sessionId}
          sessionStore={sessionStore}
          shell={shell}
          outputSubscriptionId={outputSubscriptionId}
          lease={lease}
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
      <XtermMountPoint
        terminalId={terminalId}
        isWriteEnabled={canTypeIntoShell(lease.holder) && output.isFollowing && !hasExited}
        isAwaitingOutput={!output.hasOutput && output.refusal === undefined}
        isShown={isShown}
        label={TERMINAL_OUTPUT_LABEL}
        clock={clock}
        onActivateLink={(url) => {
          void openLink(new URL(url)).then(setLinkRefusal);
        }}
        onKeystroke={output.typeKeys}
        onPaste={output.pasteText}
        onGridResize={setGridSize}
        openOutput={openOutput}
      />
      {isShown && linkRefusal ? <InlineRefusal {...linkRefusal} /> : null}
      {isShown && status.state === "exited" ? (
        <p className="meridian-terminal-pane__exit-line">
          {processEndLine({ kind: "exitCode", exitCode: status.exitCode })}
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
// No reader of a holding device's name exists yet, so a device's hold draws nothing until one is
// wired in.
function ShellLeaseLine(props: {
  readonly bridge: PlatformBridge;
  readonly sessionId: SessionId;
  readonly sessionStore: SessionStore;
  readonly shell: TerminalListEntry;
  readonly outputSubscriptionId: SubscriptionId;
  readonly lease: TerminalLeaseState;
}): React.JSX.Element | null {
  const { bridge, sessionId, sessionStore, shell, outputSubscriptionId, lease } = props;
  const takeShell = useTakeShell(
    bridge,
    { sessionId, terminalId: shell.terminalId, outputSubscriptionId },
    lease.holderDeviceId,
  );
  const stopRun = useStopRun(bridge, sessionId, lease.holderCommandId);
  return (
    <LeaseLine
      bridge={bridge}
      sessionStore={sessionStore}
      state={lease}
      deviceName={undefined}
      takeShell={takeShell}
      stopRun={stopRun}
    />
  );
}
