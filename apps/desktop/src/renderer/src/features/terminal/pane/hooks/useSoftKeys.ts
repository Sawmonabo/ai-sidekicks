import { useContext, useLayoutEffect, useRef, useState } from "react";

import {
  CoarsePointerContext,
  WindowInsetsContext,
} from "#renderer/components/OwnerWindow/context.js";
import type { XtermTerminalAdapter } from "../../emulator/xterm/adapter.js";

const CLEAR = { ctrl: false, alt: false };

/** Input and controls scoped to one shell. */
export interface SoftKeysState {
  readonly isVisible: boolean;
  readonly selected: typeof CLEAR;
  readonly onKeystroke: (data: string) => void;
  readonly press: (key: (typeof SOFT_KEYS)[number]) => void;
}

/** Keys in display order. Cursor keys depend on the current program's mode. */
export const SOFT_KEYS = [
  { label: "esc", name: "Escape", text: "\x1b" },
  { label: "tab", name: "Tab", text: "\t" },
  { label: "ctrl", name: "Control", modifier: true },
  { label: "alt", name: "Alt", modifier: true },
  { label: "←", name: "Left arrow", cursor: "D" },
  { label: "↑", name: "Up arrow", cursor: "A" },
  { label: "↓", name: "Down arrow", cursor: "B" },
  { label: "→", name: "Right arrow", cursor: "C" },
  { label: "|", name: "Pipe", text: "|" },
  { label: "/", name: "Slash", text: "/" },
  { label: "~", name: "Tilde", text: "~" },
  { label: "-", name: "Hyphen", text: "-" },
] as const;

/** A modifier belongs to this focused, writable shell and lasts for one keystroke.
 * Paste and program replies do not consume it. */
export function useSoftKeys(
  adapter: XtermTerminalAdapter | undefined,
  canType: boolean,
  typeKeys: (data: string) => void,
): SoftKeysState {
  const coarse = useContext(CoarsePointerContext);
  const { isKeyboardVisible } = useContext(WindowInsetsContext);
  const isVisible = coarse && isKeyboardVisible && canType && adapter !== undefined;
  const [selected, setSelected] = useState(CLEAR);
  // Several keystrokes can arrive in the same render. Take the selection synchronously.
  const pending = useRef(CLEAR);
  const select = (value: typeof CLEAR): void => {
    pending.current = value;
    setSelected(value);
  };
  useLayoutEffect(() => {
    if (!isVisible && pending.current !== CLEAR) {
      pending.current = CLEAR;
      setSelected(CLEAR);
    }
  }, [isVisible]);

  const onKeystroke = (data: string): void => {
    const held = pending.current;
    if (!isVisible || held === CLEAR || !data || (data.startsWith("\x1b") && data.length > 1)) {
      typeKeys(data);
      return;
    }
    select(CLEAR);
    const key = held.ctrl ? controlKey(data.charAt(0)) + data.slice(1) : data;
    typeKeys(held.alt ? "\x1b" + key : key);
  };

  return {
    isVisible,
    selected,
    onKeystroke,
    press(key) {
      if (!adapter || !isVisible || !adapter.isWriteEnabled) return;
      if ("modifier" in key) {
        const keys = pending.current;
        const next = { ...keys, [key.label]: !keys[key.label] };
        select(next.ctrl || next.alt ? next : CLEAR);
        return;
      }
      adapter.scroll.toBottom();
      if ("text" in key) {
        onKeystroke(key.text);
        return;
      }
      const { ctrl, alt } = pending.current;
      select(CLEAR);
      const modifier = 1 + (ctrl ? 4 : 0) + (alt ? 2 : 0);
      const prefix =
        modifier !== 1 ? "[1;" + String(modifier) : adapter.usesApplicationCursorKeys ? "O" : "[";
      typeKeys("\x1b" + prefix + key.cursor);
    },
  };
}

// The terminal control alphabet, including the alternate number keys.
function controlKey(key: string): string {
  if (key === " " || key === "2") return "\x00";
  if (key === "8" || key === "?") return "\x7f";
  if (key === "\x7f") return "\b";
  if (key >= "3" && key <= "7") return String.fromCharCode(27 + Number(key) - 3);
  const code = key.charCodeAt(0);
  if (code >= 97 && code <= 122) return String.fromCharCode(code - 96);
  return code >= 64 && code <= 95 ? String.fromCharCode(code - 64) : key;
}
