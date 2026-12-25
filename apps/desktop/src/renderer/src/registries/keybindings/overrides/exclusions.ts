import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import { foldChordKeyToken, isFunctionKey } from "#shared/chord.js";
import { formatChordForPlatform, splitChordTokens } from "#renderer/lib/chord/format.js";

/** Explain a key already used by text input or a focused control. */
export function excludedPressReason(
  chord: string,
  convention: KeyboardConvention,
  enterSends: boolean,
  event?: KeyboardEvent,
): string | undefined {
  const { key, modifiers } = splitChordTokens(chord);
  const token = foldChordKeyToken(key);
  const label = formatChordForPlatform(chord, convention);
  const already = (act: string) => `${label} already ${act}.`;
  if (token === "ESCAPE") return already("closes menus and dialogs");

  const mac = convention.applicationModifier === "Meta";
  const shifted = modifiers.includes("Shift");
  const altGraph = modifiers.includes("AltGraph");
  const plain = modifiers.every((modifier) => modifier === "Shift");
  const option =
    mac && event !== undefined && modifiers.every((name) => name === "Alt" || name === "Shift");
  const typed = event?.key;
  if (event?.isComposing || typed === "Process") return already("types text");
  if (!plain && !altGraph && !option) return undefined;
  if (token === "CONTEXTMENU" || (shifted && token === "F10")) {
    return already("opens the right-click menu");
  }
  if (!altGraph && isFunctionKey(token)) return undefined;
  if (typed === "Dead") return already("types text");
  if (typed !== undefined && [...typed].length === 1) {
    return already(`types ${typed.trim() === "" ? "a space" : typed}`);
  }
  if (token.length === 1 || token === "SPACE" || /^NUMPAD[0-9]$/.test(token)) {
    return already("types text");
  }
  if (option && !plain) return undefined;
  switch (token) {
    case "TAB":
      return already(shifted ? "moves the focus back" : "moves the focus");
    case "ENTER":
    case "NUMPADENTER":
      if (shifted) return already("starts a new line");
      return already(enterSends ? "sends and confirms" : "confirms and starts a new line");
    case "PAGEUP":
    case "PAGEDOWN":
      return already(shifted ? "extends the selection" : "scrolls");
    case "HOME":
    case "END":
    case "ARROWLEFT":
    case "ARROWRIGHT":
    case "ARROWUP":
    case "ARROWDOWN":
      return already(shifted ? "extends the selection" : "moves the cursor");
    case "BACKSPACE":
    case "DELETE":
      return already(token === "DELETE" && shifted ? "cuts text" : "deletes text");
    case "INSERT":
      if (shifted) return already("pastes");
  }
  return `${label} needs ${mac ? "⌘, ⌃ or ⌥" : "Ctrl or Alt"} with it.`;
}
