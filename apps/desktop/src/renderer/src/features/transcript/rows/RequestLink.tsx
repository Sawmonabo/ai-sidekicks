import { useContext } from "react";
import type { ChangeRequestIdentity } from "@ai-sidekicks/contracts/git/hosting";
import { WorkspaceFiles } from "#renderer/components/Markdown/WorkspaceFile.js";
import { useWorkspaceOpen } from "#renderer/components/Markdown/hooks/useWorkspaceOpen.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";

/** Keep the recorded request even when another branch has since taken its place in Review. */
export function RequestLink({
  request,
  label,
}: {
  readonly request: ChangeRequestIdentity;
  readonly label: string;
}): React.JSX.Element {
  const workspace = useContext(WorkspaceFiles);
  const open = workspace?.openChanges;
  const { run, refusal } = useWorkspaceOpen(
    workspace ?? WorkspaceFiles,
    request.url,
    "open Review",
  );
  if (!open) return <span>{label}</span>;
  return (
    <>
      <button
        type="button"
        className="meridian-clickable-word"
        data-copy-as-text=""
        aria-label={`Open in Review · ${label}`}
        onClick={() => run((signal) => open(signal, request))}
      >
        {label}
      </button>
      {refusal && (
        <span data-copy-excluded="">
          <InlineRefusal {...refusal} />
        </span>
      )}
    </>
  );
}
