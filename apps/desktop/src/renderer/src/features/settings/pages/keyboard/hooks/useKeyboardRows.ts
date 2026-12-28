import { useMemo } from "react";

import { commandRegistry } from "#renderer/registries/commands/registry.js";
import { useKeybindingSnapshot } from "#renderer/registries/keybindings/hooks/useKeybindingSnapshot.js";
import { keybindingOverrides } from "#renderer/registries/keybindings/overrides/store.js";
import { composeKeybindingRows, type KeybindingRow } from "../keybinding-map.js";

/** The effective shortcuts and the overrides shown by the Keyboard page and its reset action. */
export function useKeyboardRows(enabled: boolean): {
  readonly rows: readonly KeybindingRow[];
  readonly changedRows: readonly KeybindingRow[];
} {
  const snapshot = useKeybindingSnapshot(keybindingOverrides);
  const { overrides } = keybindingOverrides;
  return useMemo(() => {
    if (!enabled) return { rows: [], changedRows: [] };
    const { shippedBindings, bindings } = snapshot;
    const shipped = new Set(shippedBindings.map(({ commandId }) => commandId));
    const commands = commandRegistry.all().filter((command) => shipped.has(command.id));
    const rows = composeKeybindingRows({ commands, bindings, shippedBindings, overrides });
    return { rows, changedRows: rows.filter((row) => row.overridden) };
  }, [enabled, snapshot, overrides]);
}
