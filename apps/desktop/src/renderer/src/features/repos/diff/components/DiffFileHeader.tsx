import { useMemo } from "react";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { GLYPH_SIZE_ROW } from "#renderer/styles/glyphs.js";
import { FileActions } from "./FileActions.js";
import { FilePathLabel } from "./FilePathLabel.js";
import { diffFileChangeCounts, type DiffFile } from "../model.js";

/** The folded heading keeps the file's actions available even without text to draw. */
export function DiffFileHeader({
  file,
  line,
  reload,
  folded,
  toggle,
}: {
  readonly file: DiffFile;
  readonly line?: number | undefined;
  readonly reload: (() => void) | undefined;
  readonly folded: boolean;
  readonly toggle: () => void;
}): React.JSX.Element {
  const { insertions, deletions } = useMemo(() => diffFileChangeCounts(file), [file]);
  return (
    <>
      <HoverLabel text={file.path} textRole="visible-text">
        <button
          type="button"
          className="meridian-clickable-word meridian-diff__fold"
          aria-expanded={!folded}
          aria-label={`${folded ? "Unfold" : "Fold"} ${file.path}`}
          onClick={toggle}
        >
          <Glyph name={folded ? "chevron-right" : "chevron-down"} size={GLYPH_SIZE_ROW} />
          <FilePathLabel path={file.path} rowHasLabel />
        </button>
      </HoverLabel>
      <span className="meridian-review__added">+{insertions}</span>
      <span className="meridian-review__removed">−{deletions}</span>
      <FileActions path={file.path} reload={reload} line={line} fileRef={file.fileRef} />
    </>
  );
}
