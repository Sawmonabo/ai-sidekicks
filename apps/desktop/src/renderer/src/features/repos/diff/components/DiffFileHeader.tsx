import { useState } from "react";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { diffFileChangeCounts, type DiffFile } from "../model.js";

/** The folded heading keeps the file's actions available even without text to draw. */
export function DiffFileHeader({
  file,
  folded,
  toggle,
}: {
  readonly file: DiffFile;
  readonly folded: boolean;
  readonly toggle: () => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const copy = useClipboardCopy({ text: file.path });
  const [failure, setFailure] = useState(false);
  const { insertions, deletions } = diffFileChangeCounts(file);
  const ref = file.fileRef;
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
      {ref !== undefined && (
        <button
          type="button"
          className="meridian-clickable-word"
          onClick={() => {
            setFailure(false);
            void bridge.native.openInEditor(ref).catch(() => setFailure(true));
          }}
        >
          {failure ? "Couldn't open in editor · Try again" : "Open in editor"}
        </button>
      )}
      <CopyButton clipboardCopy={copy} label="Copy path" />
    </>
  );
}
