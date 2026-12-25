import type { PreviewBindings } from "#shared/preview.js";
import type { KeyboardConvention } from "#renderer/lib/chord/convention/contract.js";
import type { Keybinding } from "#renderer/registries/commands/keybinding.js";
import { parseChord } from "#renderer/registries/keybindings/chord.js";
import { INSPECT_COMMAND_ID } from "../../contributions/keybindings.js";
import { chordCarriesApplicationModifier } from "./claim.js";

/** The page and its containing pane accept the same three zoom shortcuts. */
export const PREVIEW_ZOOM_KEYS = [
  { key: "Equal", change: 1 },
  { key: "Minus", change: -1 },
  { key: "Digit0", change: 0 },
] as const;

/** A pane-local zoom key or an entry from the effective command table. */
export type PreviewBindingSource = Pick<Keybinding, "chord" | "yieldsToCopy" | "local"> &
  Partial<Pick<Keybinding, "commandId">>;

/**
 * Publish only parsed, literal presses. An empty publication clears the previous set on
 * recording or unbinding. A reply for an older publication cannot run a newly rebound command.
 */
export function composePreviewBindings(
  bindings: readonly PreviewBindingSource[],
  convention: KeyboardConvention,
): PreviewBindings {
  const keys: PreviewBindings["keys"][number][] = [];
  for (const binding of bindings) {
    const inspect = binding.commandId === INSPECT_COMMAND_ID;
    if (!inspect && !chordCarriesApplicationModifier(binding.chord)) continue;
    const parsed = parseChord(binding.chord, convention);
    if (!parsed.ok) continue;
    const [required, optional, key] = parsed.press;
    if (typeof key !== "string") continue;
    let action: PreviewBindings["keys"][number]["action"] = "forward";
    if (inspect) action = "inspect";
    else if (binding.yieldsToCopy) action = "yield-to-copy";
    else if (binding.local?.hold) action = "hold";
    keys.push({ press: [required, optional, key], action });
  }
  return {
    id: crypto.randomUUID(),
    keys,
  };
}
