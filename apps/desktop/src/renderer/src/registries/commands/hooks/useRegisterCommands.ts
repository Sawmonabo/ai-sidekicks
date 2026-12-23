// Contributes commands for as long as a component is mounted, and binds no chords.
//
// The registry decides which mount owns the rows. The hook releases only its own claim.
// A chord is a window-wide claim that panes would race for, so the palette is the keyboard path.

import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { useEffect } from "react";

import { commandContributionRegistry } from "../contributions.js";
import type { CommandDefinition } from "../definition.js";

/** No chords, always; frozen so a caller cannot add one. */
const NO_KEY_BINDINGS: readonly [] = Object.freeze([]);

/**
 * Contributes `commands` under `owner` while the component is mounted. `commands` must be
 * referentially stable while its contents are unchanged: a new identity re-registers the rows
 * and makes the keyboard map read again.
 */
export function useRegisterCommands(owner: string, commands: readonly CommandDefinition[]): void {
  const { isCommandTarget } = useSessionViews();
  useEffect(
    // The release withdraws this contribution alone; see `CommandContributionRelease`.
    () =>
      isCommandTarget
        ? commandContributionRegistry.contribute({ owner, commands, keyBindings: NO_KEY_BINDINGS })
        : undefined,
    [owner, commands, isCommandTarget],
  );
}
