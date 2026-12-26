import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { findComposerRenderers } from "#renderer/registries/composer/registry.js";
import { canConvertSession } from "#renderer/store/session/directory/state.js";
import { useSessionActions } from "../hooks/useSessionActions.js";

/** Converting from the list leaves the current view and its composer alone. */
export function SessionConversion({
  row,
  source,
}: {
  readonly row: SessionListEntry;
  readonly source: "header" | "row";
}): React.JSX.Element | null {
  const { edit, setEdit, bridge } = useSessionActions();
  if (
    !canConvertSession(row) ||
    edit?.kind !== "convert" ||
    edit.sessionId !== row.sessionId ||
    edit.source !== source
  ) {
    return null;
  }
  const composer = findComposerRenderers();
  if (composer === undefined) throw new Error("No composer is registered for chat conversion.");
  return (
    <composer.convert
      bridge={bridge}
      sessionId={row.sessionId}
      {...(edit.initialPath === undefined ? {} : { initialPath: edit.initialPath })}
      onClose={() => setEdit((current) => (current === edit ? undefined : current))}
    />
  );
}
