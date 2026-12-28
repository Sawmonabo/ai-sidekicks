import { useState } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import type { FilePathRef, PreloadApi } from "#shared/preload-api.js";

/** Open the provider's ignored file using the editor token issued with its notice. */
export function OpenSettingsFile({
  openInEditor,
  file,
  line,
}: {
  readonly openInEditor: PreloadApi["native"]["openInEditor"] | undefined;
  readonly file: FilePathRef;
  readonly line?: number | undefined;
}): React.JSX.Element | null {
  const [isOpening, setIsOpening] = useState(false);
  const [failure, setFailure] = useState<string>();
  if (!openInEditor) return null;
  const openFile = async (): Promise<void> => {
    setIsOpening(true);
    setFailure(undefined);
    try {
      await openInEditor(file, line);
    } catch (error) {
      const refusal = coerceToRefusal(error, "settings", "file-not-opened");
      setFailure(refusedActWords("open the file", refusal));
    } finally {
      setIsOpening(false);
    }
  };
  return (
    <>
      {" · "}
      <button
        type="button"
        className="meridian-clickable-word"
        disabled={isOpening}
        onClick={() => void openFile()}
      >
        Open the file
      </button>
      {failure === undefined ? null : (
        <AnnouncedLine element="span" words={failure} politeness="assertive" />
      )}
    </>
  );
}
