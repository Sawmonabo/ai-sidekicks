import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { useSessionActions } from "../hooks/useSessionActions.js";
import { SessionNameField } from "./SessionNameField.js";

/** The same title becomes editable from either menu or a double-click. */
export function SessionName({
  row,
  source,
  children,
}: {
  readonly row: SessionListEntry;
  readonly source: "header" | "row";
  readonly children: React.ReactNode;
}): React.JSX.Element {
  const { edit } = useSessionActions();
  return edit?.kind === "rename" && edit.sessionId === row.sessionId && edit.source === source ? (
    <SessionNameField edit={edit} initialName={row.name ?? row.firstMessagePreview ?? ""} />
  ) : (
    <>{children}</>
  );
}
