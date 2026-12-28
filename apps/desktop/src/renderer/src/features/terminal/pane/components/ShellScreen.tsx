import { COPY_OUTCOME_WORDS } from "#renderer/components/CopyButton/CopyButton.js";
import { useEffect, useLayoutEffect, useRef, useState } from "react";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { TerminalId } from "@ai-sidekicks/contracts/terminal";
import type { ShellHistory } from "../history.js";
import { FindBox } from "#renderer/components/FindBox/FindBox.js";
import { SendToDraft, type SelectionEnd } from "#renderer/components/SendToDraft/SendToDraft.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { HOST_KEYBOARD_CONVENTION } from "#renderer/services/platform/live-bridge.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { isTerminalTarget } from "#renderer/lib/editable-target.js";
import type { FindStepDirection } from "#renderer/lib/find.js";
import { terminalTargets } from "#renderer/registries/commands/terminal.js";
import { chordMatchesEvent, parseChord } from "#renderer/registries/keybindings/chord.js";
import { terminalClipboardPresses } from "#renderer/registries/keybindings/terminal.js";
import { useFindKeybindings } from "#renderer/registries/keybindings/hooks/useFindKeybindings.js";
import { pasteInWindow } from "#renderer/services/platform/clipboard/paste.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import type { XtermTerminalAdapter } from "../../emulator/xterm/adapter.js";
import { useSoftKeys } from "../hooks/useSoftKeys.js";
import { SoftKeys } from "./SoftKeys.js";

const NO_MATCHES = { resultIndex: -1, resultCount: 0 };
const CLIPBOARD = terminalClipboardPresses(HOST_KEYBOARD_CONVENTION);
const WINDOW_CLOSE = HOST_KEYBOARD_CONVENTION.windowCloseChord
  ? parseChord(HOST_KEYBOARD_CONVENTION.windowCloseChord)
  : undefined;

/** A shell's local controls. Its selection and search remain available while input is locked. */
export function ShellScreen(props: {
  readonly adapter: XtermTerminalAdapter | undefined;
  readonly history: ShellHistory;
  readonly terminalId: TerminalId;
  readonly bridge: PlatformBridge;
  readonly sessionStore: SessionStore;
  readonly isActive: boolean;
  readonly isShown: boolean;
  readonly isWriteEnabled: boolean;
  readonly typeKeys: (data: string) => void;
  readonly children: (onKeystroke: (data: string) => void) => React.ReactNode;
}): React.JSX.Element {
  const { adapter, isActive, isShown, sessionStore } = props;
  const { isFocused } = useSessionViews();
  const ownerWindow = useOwnerWindow();
  const announce = useAnnounce();
  const screen = useRef<HTMLDivElement>(null);
  const [hasInputFocus, setHasInputFocus] = useState(false);
  const keys = useSoftKeys(
    adapter,
    isActive && isFocused && isShown && props.isWriteEnabled && hasInputFocus,
    props.typeKeys,
  );
  const [selection, setSelection] = useState<SelectionEnd>();
  const [query, setQuery] = useState(() => props.history.queries.get(props.terminalId) ?? "");
  const [openCount, setOpenCount] = useState(0);
  const [matches, setMatches] = useState(NO_MATCHES);
  const copy = useClipboardCopy(
    () => ({ text: adapter?.selection ?? "" }),
    (outcome) => {
      if (outcome === "failed") announce(COPY_OUTCOME_WORDS.failed, "assertive");
    },
  );

  useEffect(() => {
    if (!adapter || !isShown) return;
    return adapter.watchSelection(setSelection);
  }, [adapter, isShown]);

  const isFinding = openCount > 0;
  useEffect(() => {
    if (!adapter || !isFinding || !isShown) return;
    const release = adapter.watchMatches(setMatches);
    if (query) {
      adapter.findNext(query, "next", true);
    } else {
      adapter.clearFind();
      setMatches(NO_MATCHES);
    }
    return release;
  }, [adapter, isFinding, query, isShown]);

  const closeFind = (): void => {
    setOpenCount(0);
    adapter?.clearFind();
    adapter?.focus();
  };
  const step = (direction: FindStepDirection): void => {
    if (!isFinding) setOpenCount(1);
    else adapter?.findNext(query, direction);
  };
  const onFindKey = useFindKeybindings(step, closeFind);

  useLayoutEffect(() => {
    const element = screen.current;
    if (!element || !adapter || !isActive || !isFocused) return;
    return terminalTargets.adopt({
      element,
      scroll: adapter.scroll,
      clear: () => {
        adapter.clear();
        // The view clears even offline. This only retires an output choice,
        // never sends input or takes control of the terminal.
        void callDaemon(props.bridge, "terminal.appearance.report", {
          source: "clearedPane",
          sessionId: heldIdAsWireId<SessionId>(sessionStore.sessionId),
          terminalId: props.terminalId,
        });
        if (isFinding) {
          adapter.clearFind();
          setMatches(NO_MATCHES);
        }
      },
      openFind: () => setOpenCount((count) => count + 1),
      closeFind,
      stepFindNext: () => step("next"),
      stepFindPrevious: () => step("previous"),
    });
  });

  const takeKey = (event: React.KeyboardEvent<HTMLDivElement>): void => {
    if (
      !adapter ||
      !isTerminalTarget(event.target) ||
      event.defaultPrevented ||
      event.nativeEvent.isComposing
    ) {
      return;
    }
    const { ctrlKey, shiftKey, metaKey, altKey, key } = event;
    if (WINDOW_CLOSE?.ok && chordMatchesEvent(WINDOW_CLOSE.press, event.nativeEvent)) {
      // Let the Window menu close this window before the emulator can encode the key.
      event.stopPropagation();
      return;
    }
    if (chordMatchesEvent(CLIPBOARD.copy, event.nativeEvent)) {
      if (adapter.selection) copy.copy();
    } else if (chordMatchesEvent(CLIPBOARD.paste, event.nativeEvent)) {
      if (event.nativeEvent.isTrusted && adapter.isWriteEnabled) {
        void pasteInWindow(
          props.bridge,
          ownerWindow.name,
          ownerWindow.document.activeElement,
        ).catch((failure: unknown) => {
          recordRejectedRequest("terminal/ShellScreen", "paste-failed", failure);
          announce("Couldn't paste", "assertive");
        });
      }
    } else if (
      shiftKey &&
      !ctrlKey &&
      !metaKey &&
      !altKey &&
      (key === "Enter" || key === "PageUp" || key === "PageDown")
    ) {
      // xterm normally consumes Shift+Page for its own scroll. Give it to the program.
      if (adapter.isWriteEnabled) {
        adapter.scroll.toBottom();
        props.typeKeys(key === "Enter" ? "\n" : key === "PageUp" ? "\x1b[5;2~" : "\x1b[6;2~");
      }
    } else {
      return;
    }
    event.preventDefault();
    event.stopPropagation();
  };

  return (
    <div
      className="meridian-terminal-pane__screen"
      ref={screen}
      onFocusCapture={(event) => setHasInputFocus(isTerminalTarget(event.target))}
      onBlurCapture={() => setHasInputFocus(false)}
      onKeyDownCapture={takeKey}
      onContextMenuCapture={(event) => {
        if (isTerminalTarget(event.target)) {
          event.preventDefault();
          event.stopPropagation();
        }
      }}
    >
      {props.children(keys.onKeystroke)}
      {keys.isVisible ? <SoftKeys keys={keys} /> : null}
      {isFinding && isShown ? (
        <FindBox
          query={query}
          label="Find in terminal"
          result={{ query, totalMatchCount: matches.resultCount }}
          areRowsShown
          currentMatchIndex={matches.resultIndex}
          openRequestCount={openCount}
          onQueryChange={(value) => {
            props.history.queries.set(props.terminalId, value);
            setQuery(value);
          }}
          onKeyDown={onFindKey}
          onStep={step}
          onClose={closeFind}
        />
      ) : null}
      {selection && isShown && !isFinding ? (
        <SendToDraft
          end={selection}
          read={() => adapter?.selection}
          append={(text) => sessionStore.composerRequests.appendToDraft(text)}
        />
      ) : null}
    </div>
  );
}
