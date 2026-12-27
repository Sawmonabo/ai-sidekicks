import { useContext } from "react";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { WorkspaceFiles } from "#renderer/components/Markdown/WorkspaceFile.js";
import { useWorkspaceOpen } from "#renderer/components/Markdown/hooks/useWorkspaceOpen.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";

/** A full file target with its visible path or a shortest unambiguous suffix. */
export function ToolFile({
  file,
  label,
  cell,
}: {
  readonly file: TranscriptFile;
  readonly label: string;
  readonly cell: string | undefined;
}): React.JSX.Element {
  const files = useContext(WorkspaceFiles);
  const open = files?.open;
  const { run, refusal } = useWorkspaceOpen(files ?? WorkspaceFiles, file.path);
  const separator = Math.max(label.lastIndexOf("/"), label.lastIndexOf("\\")) + 1;
  const path = (
    <>
      <bdi dir="rtl" className="meridian-tool-card__directory" data-hover-label-overflow="">
        <bdi dir="ltr">{label.slice(0, separator)}</bdi>
      </bdi>
      <bdi className="meridian-tool-card__filename">{label.slice(separator)}</bdi>
      {cell && <Chip mono label={cell} />}
    </>
  );
  return open ? (
    <>
      <button
        className="meridian-tool-card__path"
        type="button"
        data-copy-as-text=""
        aria-label={`Open ${[label, cell].filter(Boolean).join(" ")}`}
        onClick={(event) => {
          event.stopPropagation();
          run((signal) => open(file, signal));
        }}
      >
        {path}
      </button>
      {refusal && (
        <span data-copy-excluded="">
          <InlineRefusal {...refusal} />
        </span>
      )}
    </>
  ) : (
    <span className="meridian-tool-card__path">{path}</span>
  );
}
