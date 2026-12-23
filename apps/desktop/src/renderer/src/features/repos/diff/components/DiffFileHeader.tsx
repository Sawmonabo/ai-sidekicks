import { FileActions } from "./FileActions.js";
import { diffFileChangeCounts, type DiffFile } from "../model.js";

/** The folded heading keeps the file's actions available even without text to draw. */
export function DiffFileHeader({
  file,
  line,
  sessionId,
  folded,
  toggle,
}: {
  readonly file: DiffFile;
  readonly line?: number | undefined;
  readonly sessionId?: string | undefined;
  readonly folded: boolean;
  readonly toggle: () => void;
}): React.JSX.Element {
  const { insertions, deletions } = diffFileChangeCounts(file);
  return (
    <>
      <button
        type="button"
        className="meridian-clickable-word"
        aria-expanded={!folded}
        onClick={toggle}
      >
        {folded ? "▸" : "▾"} {file.path}
      </button>
      <span className="meridian-review__added">+{insertions}</span>
      <span className="meridian-review__removed">−{deletions}</span>
      <FileActions path={file.path} sessionId={sessionId} line={line} fileRef={file.fileRef} />
    </>
  );
}
