import { useRelatedSession } from "#renderer/registries/screens/hooks/useRelatedSessions.js";

/** Keep the recorded name after a purge, and offer the link only while its destination exists. */
export function ForkedFrom({
  sessionId,
  parent,
  label,
}: {
  readonly sessionId: string | undefined;
  readonly parent: string;
  readonly label: string;
}): React.JSX.Element {
  const { open } = useRelatedSession(sessionId, parent);
  if (!open) {
    return <span>{label}</span>;
  }
  return (
    <button type="button" className="meridian-clickable-word" data-copy-as-text="" onClick={open}>
      {label}
    </button>
  );
}
